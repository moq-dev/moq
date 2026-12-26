//! Tests for the MKV/WebM exporter.
//!
//! Round-trip tests: ingest a synthetic WebM via the importer, re-export via the
//! exporter, and assert that the re-exported bytes parse back into the same catalog
//! shape.
#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

use crate::support::media::{LateVideo, Live, Moving, SPS, marked_frame, raw_frame, video_frame};
use crate::support::mkv_export::*;
use ::hang::catalog::{AudioCodec, VideoCodec};
use bytes::Bytes;
use moq_mux::container::mkv::Export;
use std::io::Cursor;
use std::time::Duration;
use webm_iterable::WebmIterator;
use webm_iterable::matroska_spec::{Master, MatroskaSpec, SimpleBlock};

#[tokio::test(start_paused = true)]
async fn export_header_roundtrip_vp9_opus() {
	// Build a tiny synthetic WebM with one VP9 video track and one Opus audio track.
	let import_bytes = synth_webm();

	// Ingest into a broadcast.
	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = moq_mux::container::mkv::Import::new(producer, catalog.reserve());
	let buf = bytes::BytesMut::from(import_bytes.as_slice());
	importer.decode(&buf).unwrap();
	let _finished = importer.finish().unwrap();

	// Now subscribe via the exporter and pull bytes.
	let catalog_stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = moq_mux::container::mkv::Export::new(crate::support::announced(&consumer).await, catalog_stream);

	// First `next()` should give us the header (EBML + Segment-start + Info + Tracks).
	let header = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out")
		.expect("exporter result")
		.expect("expected header bytes");

	// Parse the emitted header back and assert structure.
	let mut cursor = Cursor::new(header.as_ref());
	let iter = WebmIterator::new(
		&mut cursor,
		&[
			MatroskaSpec::Ebml(Master::Start),
			MatroskaSpec::Tracks(Master::Start),
			MatroskaSpec::TrackEntry(Master::Start),
			MatroskaSpec::Info(Master::Start),
		],
	);

	let mut saw_ebml = false;
	let mut saw_segment_start = false;
	let mut saw_info = false;
	let mut track_entries: Vec<Vec<MatroskaSpec>> = Vec::new();

	for tag in iter {
		match tag.expect("parse header") {
			MatroskaSpec::Ebml(Master::Full(children)) => {
				saw_ebml = true;
				let doc_type = children
					.iter()
					.find_map(|c| {
						if let MatroskaSpec::DocType(d) = c {
							Some(d.clone())
						} else {
							None
						}
					})
					.expect("DocType in header");
				assert_eq!(doc_type, "webm", "should be webm when only VP9+Opus");
			}
			MatroskaSpec::Segment(Master::Start) => saw_segment_start = true,
			MatroskaSpec::Info(Master::Full(children)) => {
				saw_info = true;
				let scale = children
					.iter()
					.find_map(|c| {
						if let MatroskaSpec::TimestampScale(v) = c {
							Some(*v)
						} else {
							None
						}
					})
					.expect("TimestampScale");
				assert_eq!(scale, 1_000_000);
			}
			MatroskaSpec::Tracks(Master::Full(entries)) => {
				for entry in entries {
					if let MatroskaSpec::TrackEntry(Master::Full(children)) = entry {
						track_entries.push(children);
					}
				}
			}
			_ => {}
		}
	}

	assert!(saw_ebml, "header missing EBML");
	assert!(saw_segment_start, "header missing Segment::Start");
	assert!(saw_info, "header missing Info");
	assert_eq!(track_entries.len(), 2, "expected 2 track entries (1 video + 1 audio)");

	let codec_ids: Vec<String> = track_entries
		.iter()
		.map(|e| {
			e.iter()
				.find_map(|c| {
					if let MatroskaSpec::CodecID(s) = c {
						Some(s.clone())
					} else {
						None
					}
				})
				.unwrap()
		})
		.collect();
	assert!(codec_ids.iter().any(|c| c == "V_VP9"));
	assert!(codec_ids.iter().any(|c| c == "A_OPUS"));

	// Verify the round-trip by re-importing the header (a header alone is enough
	// to populate the catalog).
	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let catalog2 = moq_mux::catalog::Producer::new(&mut broadcast2, moq_mux::catalog::Config::default()).unwrap();
	let mut importer2 = moq_mux::container::mkv::Import::new(broadcast2, catalog2.reserve());
	let hbuf = bytes::BytesMut::from(header.as_ref());
	importer2.decode(&hbuf).unwrap();
	let snap = catalog2.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	assert_eq!(snap.audio.renditions.len(), 1);

	let v = snap.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::VP9(_)));
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Opus));
	assert_eq!(a.sample_rate, 48000);
}

/// MP3 (config in band, no codec private) survives an import -> export -> re-import
/// round trip as the `A_MPEG/L3` track entry.
#[tokio::test(start_paused = true)]
async fn export_header_roundtrip_mp3() {
	let import_bytes = synth_matroska_mp3();

	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = moq_mux::container::mkv::Import::new(producer, catalog.reserve());
	importer
		.decode(&bytes::BytesMut::from(import_bytes.as_slice()))
		.unwrap();
	let _finished = importer.finish().unwrap();

	let catalog_stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = moq_mux::container::mkv::Export::new(crate::support::announced(&consumer).await, catalog_stream);

	let header = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out")
		.expect("exporter result")
		.expect("expected header bytes");

	// Re-import the exported header and confirm the codec rebuilds.
	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let catalog2 = moq_mux::catalog::Producer::new(&mut broadcast2, moq_mux::catalog::Config::default()).unwrap();
	let mut importer2 = moq_mux::container::mkv::Import::new(broadcast2, catalog2.reserve());
	importer2.decode(&bytes::BytesMut::from(header.as_ref())).unwrap();

	let snap = catalog2.snapshot();
	assert_eq!(snap.audio.renditions.len(), 1);
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Mp3));
	assert_eq!(a.sample_rate, 44100);
	assert_eq!(a.channel_count, 2);
}

/// Build a small Matroska with a single MP3 audio track (no codec private).
fn synth_matroska_mp3() -> Vec<u8> {
	use webm_iterable::WebmWriter;

	let tags: Vec<MatroskaSpec> = vec![
		MatroskaSpec::Ebml(Master::Full(vec![
			MatroskaSpec::DocType("matroska".to_string()),
			MatroskaSpec::DocTypeVersion(2),
			MatroskaSpec::DocTypeReadVersion(2),
		])),
		MatroskaSpec::Segment(Master::Start),
		MatroskaSpec::Info(Master::Full(vec![MatroskaSpec::TimestampScale(1_000_000)])),
		MatroskaSpec::Tracks(Master::Full(vec![MatroskaSpec::TrackEntry(Master::Full(vec![
			MatroskaSpec::TrackNumber(1),
			MatroskaSpec::TrackUID(1),
			MatroskaSpec::TrackType(2),
			MatroskaSpec::CodecID("A_MPEG/L3".to_string()),
			MatroskaSpec::Audio(Master::Full(vec![
				MatroskaSpec::SamplingFrequency(44100.0),
				MatroskaSpec::Channels(2),
			])),
		]))])),
		MatroskaSpec::Cluster(Master::Start),
		MatroskaSpec::Timestamp(0),
		SimpleBlock::new_uncheked(b"mp3-frame", 1, 0, false, None, false, true).into(),
		MatroskaSpec::Cluster(Master::End),
		MatroskaSpec::Segment(Master::End),
	];

	let mut dest = Cursor::new(Vec::new());
	{
		let mut writer = WebmWriter::new(&mut dest);
		for tag in &tags {
			writer.write(tag).unwrap();
		}
		writer.flush().unwrap();
	}
	dest.into_inner()
}

/// A mid-stream subscriber may poll the exporter before the catalog track has
/// arrived. With `tracks` empty, `header_ready()` must not be vacuously true and
/// drive `build_header` into a "no catalog snapshot" error; it should stay
/// pending until the catalog lands.
#[tokio::test(start_paused = true)]
async fn export_waits_for_catalog_before_header() {
	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	// The catalog track exists (so the subscriber can attach) but no renditions
	// have been published yet: `tracks` stays empty on the first polls.
	let _catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	let catalog_stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut exporter = moq_mux::container::mkv::Export::new(crate::support::announced(&consumer).await, catalog_stream);

	// next() must remain pending (timing out), not surface a "no catalog
	// snapshot" error from a vacuously-ready empty track set.
	let result = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next()).await;
	assert!(
		result.is_err(),
		"exporter should stay pending before any rendition arrives, got {result:?}"
	);

	drop(producer);
}

#[tokio::test(start_paused = true)]
async fn export_rejects_cmaf_track() {
	// A catalog advertising a Cmaf-container video track: the exporter should bail.
	use ::hang::catalog::{Container, H264, VideoConfig};

	let live = Live::new(".avc1", |catalog, name| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		config.coded_width = Some(640);
		config.coded_height = Some(480);
		config.description = Some(Bytes::from(vec![0u8; 8]));
		config.container = Container::Cmaf {
			init: Bytes::from(vec![0u8; 32]),
		};
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});

	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	let result = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out");

	let err = result.expect_err("expected an error");
	assert!(err.to_string().contains("CMAF"), "expected CMAF rejection, got: {err}");
}

#[tokio::test(start_paused = true)]
async fn zero_fragment_duration_emits_without_successor() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();

	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	let header = chunk_now(&mut exporter).await;
	let cluster = chunk_now(&mut exporter).await;
	assert_eq!(count_blocks(&header, &cluster), 1, "the cluster carries the live frame");
}

/// A cap set while a cluster is open applies from the next frame.
#[tokio::test(start_paused = true)]
async fn reconfigured_zero_duration_opens_a_cluster_per_frame() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(33_000, false)).unwrap();

	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	let mut mkv = drain_now(&mut exporter).await.unwrap();
	assert_eq!(
		clusters(&mkv),
		[(0, vec![0, 33])],
		"both frames share the GOP's cluster"
	);

	let mut exporter = exporter.with_fragment_duration(std::time::Duration::ZERO);
	live.track.write(video_frame(66_000, false)).unwrap();
	live.track.write(video_frame(100_000, false)).unwrap();
	mkv.extend(drain_now(&mut exporter).await.unwrap());
	assert_eq!(clusters(&mkv), [(0, vec![0, 33]), (66, vec![0]), (100, vec![0])]);
}

/// Every frame of a live audio-only export goes out as it arrives, all in one cluster.
#[tokio::test(start_paused = true)]
async fn audio_only_emits_each_block_as_it_arrives() {
	let mut config = ::hang::catalog::AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	let mut mkv = chunk_now(&mut exporter).await.to_vec();
	for index in 0..4 {
		live.track.write(raw_frame(index * 20_000, b"aac", true)).unwrap();
		mkv.extend(chunk_now(&mut exporter).await);
		assert_eq!(blocks(mkv.clone()).len() as u64, index + 1);
	}
	assert_eq!(clusters(&mkv), [(0, vec![0, 20, 40, 60])]);
}

/// Video goes out mid-GOP, and only a keyframe opens another cluster. Audio ahead of the first
/// keyframe shares that GOP's cluster.
#[tokio::test(start_paused = true)]
async fn video_emits_blocks_mid_gop() {
	let mut live = declared_avc();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.reorder = None;
	}
	let mut audio = add_aac(&mut live);
	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	let mut mkv = chunk_now(&mut exporter).await.to_vec();
	audio.write(raw_frame(0, b"aac", true)).unwrap();
	mkv.extend(chunk_now(&mut exporter).await);
	for index in 0..6 {
		live.track
			.write(video_frame(10_000 + index * 40_000, index % 3 == 0))
			.unwrap();
		mkv.extend(chunk_now(&mut exporter).await);
		assert_eq!(blocks(mkv.clone()).len() as u64, index + 2);
	}
	assert_eq!(clusters(&mkv), [(0, vec![0, 10, 50, 90]), (130, vec![0, 40, 80])]);
}

/// A block past the cap, or past what the block-relative timestamp can state, opens a cluster.
#[tokio::test(start_paused = true)]
async fn clusters_roll_over_on_the_cap_and_on_overflow() {
	use std::time::Duration;
	type Clusters = Vec<(u64, Vec<i16>)>;
	let cases: [(Option<Duration>, &[u64], Clusters); 4] = [
		(
			None,
			&[5, 32_772, 32_773, 32_793],
			vec![(5, vec![0, 32_767]), (32_773, vec![0, 20])],
		),
		// A cap past the overflow still rolls over on it.
		(
			Some(Duration::from_secs(60)),
			&[0, 32_767, 32_768],
			vec![(0, vec![0, 32_767]), (32_768, vec![0])],
		),
		(
			Some(Duration::from_millis(40)),
			&[0, 20, 40, 60, 80],
			vec![(0, vec![0, 20]), (40, vec![0, 20]), (80, vec![0])],
		),
		(
			Some(Duration::ZERO),
			&[0, 20, 40],
			vec![(0, vec![0]), (20, vec![0]), (40, vec![0])],
		),
	];
	for (cap, timestamps, expected) in cases {
		let mut config = ::hang::catalog::AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		let mut live = Live::audio(config);
		let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
			.with_fragment_duration(cap);
		let mut mkv = chunk_now(&mut exporter).await.to_vec();
		for timestamp in timestamps {
			live.track.write(raw_frame(timestamp * 1000, b"aac", true)).unwrap();
			mkv.extend(chunk_now(&mut exporter).await);
		}
		assert_eq!(clusters(&mkv), expected, "cap={cap:?}");
	}
}

/// A real clip with B-frames and audio, exported under each kind of cluster rollover, imports back
/// whole and decodes in ffmpeg without complaint. ffmpeg reads the packets the blocks state.
#[tokio::test(start_paused = true)]
async fn importer_and_ffmpeg_read_unknown_size_clusters() {
	use std::time::Duration;

	let data = include_bytes!("../../src/container/ts/test_data/bbb5s_cbr.ts");
	let mut payloads = Vec::new();
	for cap in [None, Some(Duration::from_millis(300)), Some(Duration::ZERO)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
		import.decode_at(&bytes::BytesMut::from(&data[..]), None).unwrap();
		let _finished = import.finish().unwrap();
		catalog.finish().unwrap();
		let stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut exporter = moq_mux::container::mkv::Export::new(crate::support::announced(&consumer).await, stream)
			.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY))
			.with_fragment_duration(cap);
		let mkv = drain_now(&mut exporter).await.unwrap();

		let mut packets: Vec<i64> = clusters(&mkv)
			.into_iter()
			.flat_map(|(start, blocks)| blocks.into_iter().map(move |rel| start as i64 + i64::from(rel)))
			.collect();
		packets.sort();
		assert!(packets.len() > 200, "cap={cap:?}: {} blocks", packets.len());

		let probed = ffmpeg_tool("ffprobe", &["-show_entries", "packet=pts", "-of", "csv=p=0"], &mkv);
		let mut probed: Vec<i64> = probed
			.lines()
			.map(|line| line.trim_end_matches(',').parse().unwrap())
			.collect();
		probed.sort();
		assert_eq!(probed, packets, "cap={cap:?}");
		ffmpeg_tool("ffmpeg", &["-xerror", "-f", "null", "-"], &mkv);

		let catalog = reimport(&mkv);
		assert_eq!((catalog.video.renditions.len(), catalog.audio.renditions.len()), (1, 1));
		payloads.push((packets, blocks(mkv)));
	}
	assert!(
		payloads.windows(2).all(|pair| pair[0] == pair[1]),
		"the cap only moves cluster boundaries"
	);
}

/// What an ffmpeg `tool` prints reading `mkv` from a pipe, which it must do without a warning.
fn ffmpeg_tool(tool: &str, args: &[&str], mkv: &[u8]) -> String {
	use std::io::Write;
	use std::process::Stdio;

	let mut child = std::process::Command::new(tool)
		.args(["-v", "warning", "-i", "pipe:0"])
		.args(args)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("ffmpeg is in the dev shell");
	let mut stdin = child.stdin.take().unwrap();
	let mkv = mkv.to_vec();
	let writer = std::thread::spawn(move || stdin.write_all(&mkv));
	let output = child.wait_with_output().unwrap();
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(output.status.success() && stderr.is_empty(), "{tool}: {stderr}");
	writer.join().unwrap().unwrap();
	String::from_utf8(output.stdout).unwrap()
}

/// Each cluster's timestamp and its blocks' relative ones, in file order.
fn clusters(mkv: &[u8]) -> Vec<(u64, Vec<i16>)> {
	let mut clusters = Vec::new();
	for tag in WebmIterator::new(&mut Cursor::new(mkv), &[]) {
		match tag.unwrap() {
			MatroskaSpec::Timestamp(start) => clusters.push((start, Vec::new())),
			MatroskaSpec::SimpleBlock(data) => {
				let block = SimpleBlock::try_from(&data).unwrap();
				clusters
					.last_mut()
					.expect("a block in a cluster")
					.1
					.push(block.timestamp);
			}
			_ => {}
		}
	}
	clusters
}

/// A rendition the catalog moves to another track, in its broadcast or a sibling one, writes
/// that track's media from then on under the track number the header declared, and none of
/// the track it left.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_continues_on_its_new_track() {
	use crate::support::media::{Moving, marked_frame, marks};

	for (track, broadcast) in [("b", None), ("a", Some("other"))] {
		let mut moving = Moving::new();
		let mut exporter = moq_mux::container::mkv::Export::new(moving.source().await, moving.catalog_stream().await);
		let mut out = Vec::new();
		for i in 0..45 {
			moving.a.write(marked_frame(i, 0xa1)).unwrap();
			out.extend(drain_now(&mut exporter).await.unwrap());
		}

		moving.point(track, broadcast, SPS);
		// Showing the picture at another aspect decodes the same.
		{
			let mut catalog = moving.catalog.modify(None).unwrap();
			let config = catalog.video.renditions.get_mut(Moving::RENDITION).unwrap();
			(config.display_aspect_width, config.display_aspect_height) = (Some(16), Some(9));
		}
		out.extend(drain_now(&mut exporter).await.unwrap());
		let next = match broadcast {
			None => &mut moving.b,
			Some(_) => &mut moving.other,
		};
		for i in 45..120 {
			moving.a.write(marked_frame(i, 0xa2)).unwrap();
			if i >= 60 {
				next.write(marked_frame(i, 0xb1)).unwrap();
			}
			out.extend(drain_now(&mut exporter).await.unwrap());
		}

		let expected: Vec<u8> = [vec![0xa1; 45], vec![0xb1; 60]].concat();
		assert_eq!(marks(&out), expected, "moved to {track} in {broadcast:?}");
		let numbers: std::collections::HashSet<u64> = WebmIterator::new(&mut Cursor::new(out), &[])
			.filter_map(|tag| match tag {
				Ok(MatroskaSpec::SimpleBlock(data)) => Some(SimpleBlock::try_from(&data).unwrap().track),
				_ => None,
			})
			.collect();
		assert_eq!(numbers.len(), 1, "every block is written under the declared track");
	}
}

/// A capture that loses its microphone fails the audio track, keeps it listed while it drains,
/// and lists the reopened one under a new name, either before or after a reader sees the failure.
/// The replacement continues under the audio track number the header declared while the video
/// plays on.
#[tokio::test(start_paused = true)]
async fn a_failed_rendition_continues_on_its_replacement() {
	for listed_first in [false, true] {
		let mut live = Live::avc3();
		let mut audio = add_aac(&mut live);
		let failed = audio.name().to_string();
		live.track.write(video_frame(0, true)).unwrap();
		audio.write(raw_frame(0, b"old", true)).unwrap();
		let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(moq_mux::container::Delay::default().with_max(std::time::Duration::from_secs(5)));
		let mut out = drain_now(&mut exporter).await.unwrap();

		let mut replacement = None;
		if listed_first {
			replacement = Some(add_aac(&mut live));
			out.extend(drain_now(&mut exporter).await.unwrap());
		}
		audio.write(raw_frame(20_000, b"old", true)).unwrap();
		out.extend(drain_now(&mut exporter).await.unwrap());
		drop(audio);
		live.track.write(video_frame(100_000, true)).unwrap();
		out.extend(drain_now(&mut exporter).await.unwrap());
		let mut replacement = replacement.unwrap_or_else(|| add_aac(&mut live));
		// The new microphone is captioned in another language, which decodes the same.
		live.catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.get_mut(replacement.name())
			.unwrap()
			.lang = Some("es".into());
		out.extend(drain_now(&mut exporter).await.unwrap());
		for ms in [200, 220, 240] {
			replacement.write(raw_frame(ms * 1000, b"new", true)).unwrap();
			out.extend(drain_now(&mut exporter).await.unwrap());
		}
		live.catalog.modify(None).unwrap().audio.renditions.remove(&failed);
		live.track.write(video_frame(300_000, true)).unwrap();
		out.extend(drain_now(&mut exporter).await.unwrap());
		drop(live.track.finish().unwrap());
		let _finished = replacement.finish().unwrap();
		live.catalog.finish().unwrap();
		while let Some(chunk) = exporter.next().await.unwrap() {
			out.extend_from_slice(&chunk);
		}

		let blocks = blocks(out);
		let audio: Vec<_> = blocks
			.iter()
			.filter(|(_, payload)| payload.as_slice() == b"old" || payload.as_slice() == b"new")
			.collect();
		let payloads: Vec<&[u8]> = audio.iter().map(|(_, payload)| payload.as_slice()).collect();
		assert_eq!(
			payloads,
			[&b"old"[..], b"old", b"new", b"new", b"new"],
			"listed first: {listed_first}"
		);
		let numbers: std::collections::HashSet<u64> = audio.iter().map(|(number, _)| *number).collect();
		assert_eq!(numbers.len(), 1, "the replacement writes under the declared track");
		assert_eq!(blocks.len(), audio.len() + 3, "the video played on");
	}
}

/// An audio-only export whose replacement was listed before the failure reads it from the poll
/// that continues the failed track: nothing else would wake the export for its first frames.
#[tokio::test(start_paused = true)]
async fn a_continued_track_wakes_the_export() {
	use std::future::Future;

	let mut config = ::hang::catalog::AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	live.track.write(raw_frame(0, b"old", true)).unwrap();
	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	let mut out = drain_now(&mut exporter).await.unwrap();
	let mut replacement = add_aac(&mut live);
	out.extend(drain_now(&mut exporter).await.unwrap());

	let woken = std::sync::Arc::new(crate::support::media::Woken::default());
	let waker = std::task::Waker::from(woken.clone());
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = Box::pin(exporter.next());
	assert!(next.as_mut().poll(&mut cx).is_pending());
	drop(live.track);
	assert!(woken.take(), "the failure woke the export");
	assert!(next.as_mut().poll(&mut cx).is_pending());
	replacement.write(raw_frame(200_000, b"new", true)).unwrap();
	kio::clock::sleep(std::time::Duration::from_millis(10)).await;
	assert!(woken.take(), "the replacement's frames woke the export");
	drop(next);

	let _finished = replacement.finish().unwrap();
	live.catalog.finish().unwrap();
	while let Some(chunk) = exporter.next().await.unwrap() {
		out.extend_from_slice(&chunk);
	}
	let payloads: Vec<Vec<u8>> = blocks(out).into_iter().map(|(_, payload)| payload).collect();
	assert_eq!(payloads, [b"old".to_vec(), b"new".to_vec()]);
}

/// A video track that fails before its codec configuration declares nothing, so the header goes
/// out with the audio that still plays.
#[tokio::test(start_paused = true)]
async fn a_track_failing_before_its_config_leaves_the_header_to_the_rest() {
	let mut config = ::hang::catalog::AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let video = live.add_track(".avc3", Live::insert_avc3);
	live.track.write(raw_frame(0, b"aud", true)).unwrap();
	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	assert!(
		drain_now(&mut exporter).await.unwrap().is_empty(),
		"the header waits on the video"
	);
	drop(video);
	live.track.write(raw_frame(20_000, b"aud", true)).unwrap();
	let out = drain_now(&mut exporter).await.unwrap();
	assert!(
		!blocks(out).is_empty(),
		"the header went out without the video, then the audio"
	);

	// The header declared no video track, so a replacement can't continue the one it left out.
	let replacement = live.add_track(".avc3", Live::insert_avc3);
	let err = drain_now(&mut exporter).await.unwrap_err();
	assert!(
		matches!(&err, moq_mux::Error::Mkv(moq_mux::container::mkv::Error::HeaderAddedTrack(added)) if added == replacement.name()),
		"{err:?}"
	);
}

/// A rendition that joins after the header waits only while a declared track of its kind could
/// still fail: once that one ends cleanly, it is a track the header never declared.
#[tokio::test(start_paused = true)]
async fn a_spare_rendition_fails_once_its_kind_ends_cleanly() {
	let mut live = Live::avc3();
	let mut audio = add_aac(&mut live);
	live.track.write(video_frame(0, true)).unwrap();
	audio.write(raw_frame(0, b"old", true)).unwrap();
	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	drain_now(&mut exporter).await.unwrap();

	let spare = add_aac(&mut live);
	drain_now(&mut exporter).await.unwrap();
	let _finished = audio.finish().unwrap();
	let err = drain_now(&mut exporter).await.unwrap_err();
	assert!(
		matches!(&err, moq_mux::Error::Mkv(moq_mux::container::mkv::Error::HeaderAddedTrack(added)) if added == spare.name()),
		"{err:?}"
	);
}

/// With nothing else reading, a track dropped unfinished still fails the export.
#[tokio::test(start_paused = true)]
async fn the_last_dropped_track_fails_the_export() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	drain_now(&mut exporter).await.unwrap();
	drop(live.track);
	let err = drain_now(&mut exporter).await.unwrap_err();
	assert!(matches!(err, moq_mux::Error::Moq(moq_net::Error::Dropped)), "{err:?}");
}

/// The header's TrackEntry carries the rendition's first avcC, which a move to a track
/// described by another SPS cannot change mid-file. It fails before writing any of that track.
#[tokio::test(start_paused = true)]
async fn a_rendition_moved_to_another_codec_configuration_fails() {
	use crate::support::media::{Moving, marked_frame, marks};

	let mut moving = Moving::new();
	let mut exporter = moq_mux::container::mkv::Export::new(moving.source().await, moving.catalog_stream().await);
	let mut out = Vec::new();
	for i in 0..30 {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
		out.extend(drain_now(&mut exporter).await.unwrap());
	}

	moving.point("b", None, crate::support::media::Moving::MAIN_SPS);
	out.extend(drain_now(&mut exporter).await.unwrap());
	moving.b.write(marked_frame(30, 0xb1)).unwrap();
	let err = drain_now(&mut exporter).await.unwrap_err();
	assert!(
		matches!(&err, moq_mux::Error::Mkv(moq_mux::container::mkv::Error::TrackChanged(name)) if name == Moving::RENDITION),
		"{err:?}"
	);
	assert!(!marks(&out).contains(&0xb1));
}

/// A move to a CMAF track is refused like a CMAF rendition listed from the start.
#[tokio::test(start_paused = true)]
async fn a_rendition_moved_to_a_cmaf_track_fails() {
	use crate::support::media::{Moving, marked_frame};

	let mut moving = Moving::new();
	let mut exporter = moq_mux::container::mkv::Export::new(moving.source().await, moving.catalog_stream().await);
	for i in 0..30 {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
		drain_now(&mut exporter).await.unwrap();
	}

	let mut config = Moving::config("b", None, SPS);
	config.container = ::hang::catalog::Container::Cmaf {
		init: Bytes::from(vec![0u8; 32]),
	};
	moving
		.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(Moving::RENDITION.to_string(), config);
	let err = drain_now(&mut exporter).await.unwrap_err();
	assert!(
		matches!(&err, moq_mux::Error::Mkv(moq_mux::container::mkv::Error::UnsupportedCmafTrack { name, .. }) if name == Moving::RENDITION),
		"{err:?}"
	);
}

/// SimpleBlock count of one cluster, parsed behind the file header.
fn count_blocks(header: &[u8], cluster: &[u8]) -> usize {
	let mut cursor = Cursor::new([header, cluster].concat());
	WebmIterator::new(&mut cursor, &[])
		.filter(|tag| matches!(tag, Ok(MatroskaSpec::SimpleBlock(_))))
		.count()
}

/// Build a small WebM with one VP9 video track and one Opus audio track.
fn synth_webm() -> Vec<u8> {
	use webm_iterable::WebmWriter;

	let mut opus_head = Vec::new();
	opus_head.extend_from_slice(b"OpusHead");
	opus_head.push(1); // version
	opus_head.push(2); // channels
	opus_head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
	opus_head.extend_from_slice(&48000u32.to_le_bytes()); // sample rate
	opus_head.extend_from_slice(&0i16.to_le_bytes()); // gain
	opus_head.push(0); // mapping family

	let tags: Vec<MatroskaSpec> = vec![
		MatroskaSpec::Ebml(Master::Full(vec![
			MatroskaSpec::DocType("webm".to_string()),
			MatroskaSpec::DocTypeVersion(2),
			MatroskaSpec::DocTypeReadVersion(2),
		])),
		MatroskaSpec::Segment(Master::Start),
		MatroskaSpec::Info(Master::Full(vec![MatroskaSpec::TimestampScale(1_000_000)])),
		MatroskaSpec::Tracks(Master::Full(vec![
			MatroskaSpec::TrackEntry(Master::Full(vec![
				MatroskaSpec::TrackNumber(1),
				MatroskaSpec::TrackUID(1),
				MatroskaSpec::TrackType(1),
				MatroskaSpec::CodecID("V_VP9".to_string()),
				MatroskaSpec::Video(Master::Full(vec![
					MatroskaSpec::PixelWidth(640),
					MatroskaSpec::PixelHeight(480),
				])),
			])),
			MatroskaSpec::TrackEntry(Master::Full(vec![
				MatroskaSpec::TrackNumber(2),
				MatroskaSpec::TrackUID(2),
				MatroskaSpec::TrackType(2),
				MatroskaSpec::CodecID("A_OPUS".to_string()),
				MatroskaSpec::CodecPrivate(opus_head),
				MatroskaSpec::Audio(Master::Full(vec![
					MatroskaSpec::SamplingFrequency(48000.0),
					MatroskaSpec::Channels(2),
				])),
			])),
		])),
		MatroskaSpec::Segment(Master::End),
	];

	let mut dest = Cursor::new(Vec::new());
	{
		let mut writer = WebmWriter::new(&mut dest);
		for tag in &tags {
			writer.write(tag).unwrap();
		}
	}
	dest.into_inner()
}

/// A live container export holds a frame for the configured release delay.
#[tokio::test(start_paused = true)]
async fn configured_delay_holds_live_frames() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(
			moq_mux::container::Delay::default()
				.with_min(std::time::Duration::from_millis(100))
				.with_max(std::time::Duration::from_millis(100)),
		)
		.with_fragment_duration(Some(std::time::Duration::ZERO));
	assert!(export.next().await.unwrap().is_some(), "container header");
	live.track.write(raw_frame(0, &[0xde, 0xad], true)).unwrap();
	assert!(
		kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
			.await
			.is_err(),
		"the release delay must hold a live frame instead of emitting on arrival"
	);
}

/// Release deadlines survive source EOS, and expired frames never reach the container.
#[tokio::test(start_paused = true)]
async fn delay_drops_late_frames_and_drains_the_final_frame() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let delay = std::time::Duration::from_millis(100);
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(std::time::Duration::ZERO);
	export.next().await.unwrap().unwrap();
	let start = kio::clock::now();
	live.track.write(raw_frame(0, b"first", true)).unwrap();
	let first = export.next().await.unwrap().unwrap();
	assert!(first.windows(5).any(|part| part == b"first"));
	assert!(start.elapsed() >= delay);

	// This frame's 120ms deadline has already passed.
	tokio::time::advance(std::time::Duration::from_millis(200)).await;
	assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
	live.track.write(raw_frame(20_000, b"expired", true)).unwrap();
	// Sent a delay ahead: any further would be a step in its timeline, which re-acquires.
	live.track.write(raw_frame(300_000, b"final", true)).unwrap();
	drop(live.track.finish().unwrap());
	live.catalog.finish().unwrap();
	let final_frame = export.next().await.unwrap().unwrap();
	assert!(final_frame.windows(5).any(|part| part == b"final"));
	assert!(!final_frame.windows(7).any(|part| part == b"expired"));
	assert!(start.elapsed() >= std::time::Duration::from_millis(400));
	assert!(export.next().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn decode_order_is_independent_of_cross_track_arrival_order() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig, Container};
	for reversed in [false, true] {
		let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		config.container = Container::Legacy;
		let mut live = Live::audio(config.clone());
		let mut other = live.add_track("other", |catalog, name| {
			catalog.modify(None).unwrap().audio.renditions.insert(name, config);
		});
		let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(
				moq_mux::container::Delay::default()
					.with_min(std::time::Duration::from_millis(100))
					.with_max(std::time::Duration::from_millis(100)),
			)
			.with_fragment_duration(std::time::Duration::ZERO);
		export.next().await.unwrap().unwrap();
		live.track.write(raw_frame(0, b"initial-a", true)).unwrap();
		other.write(raw_frame(0, b"initial-b", true)).unwrap();
		export.next().await.unwrap().unwrap();
		export.next().await.unwrap().unwrap();
		if reversed {
			other.write(raw_frame(100_000, b"earlier", true)).unwrap();
		} else {
			live.track.write(raw_frame(200_000, b"later", true)).unwrap();
		}
		assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
		tokio::time::advance(std::time::Duration::from_millis(20)).await;
		if reversed {
			live.track.write(raw_frame(200_000, b"later", true)).unwrap();
		} else {
			other.write(raw_frame(100_000, b"earlier", true)).unwrap();
		}
		let first = export.next().await.unwrap().unwrap();
		let second = export.next().await.unwrap().unwrap();
		assert!(first.windows(7).any(|part| part == b"earlier"));
		assert!(second.windows(5).any(|part| part == b"later"));
	}
}

/// A disabled rendition stays out of the header. One disabled after the header keeps its
/// track, idle, without ending the export, and resumes when it re-enables.
#[tokio::test(start_paused = true)]
async fn disabled_renditions_stay_out_of_the_header_and_idle_after_it() {
	use ::hang::catalog::{AAC, AudioConfig, Container};

	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	config.container = Container::Legacy;
	let mut live = Live::audio(config.clone());
	let main = live.track.name().to_string();
	let mut other = live.add_track("other", |catalog, name| {
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(name, config.clone());
	});
	let _disabled = live.add_track("disabled", |catalog, name| {
		let mut config = config.clone();
		config.enabled = false;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	});
	let set_enabled = |live: &mut Live, enabled: bool| {
		live.catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.get_mut(&main)
			.unwrap()
			.enabled = enabled;
	};

	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	let header = chunk_now(&mut export).await;
	let mut cursor = Cursor::new(header.as_ref());
	let entries = WebmIterator::new(&mut cursor, &[])
		.filter(|tag| matches!(tag, Ok(MatroskaSpec::TrackEntry(Master::Start))))
		.count();
	assert_eq!(entries, 2, "the disabled rendition is left out");

	set_enabled(&mut live, false);
	other.write(raw_frame(0, b"other-0", true)).unwrap();
	assert!(chunk_now(&mut export).await.windows(7).any(|part| part == b"other-0"));

	set_enabled(&mut live, true);
	live.track.write(raw_frame(20_000, b"main-1", true)).unwrap();
	assert!(chunk_now(&mut export).await.windows(6).any(|part| part == b"main-1"));
}

/// Live B-frames, read as they are sent, keep every frame and its presentation order: the
/// bound on what the decode clock holds never cuts a valid reorder short.
#[tokio::test(start_paused = true)]
async fn live_reordered_video_keeps_every_frame() {
	use crate::support::h264::SPS_PYRAMID;
	use crate::support::media::sps_frame;
	use std::time::Duration;
	let frame = 40_000;
	let mut live = Live::avc3();
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(
			moq_mux::container::Delay::default()
				.with_min(Duration::from_millis(500))
				.with_max(Duration::from_millis(500)),
		)
		.with_fragment_duration(Duration::ZERO);
	// A B-pyramid in decode order, a group of nine 40 ms frames at a time.
	let pyramid = [0, 4, 2, 1, 3, 8, 6, 5, 7];
	let order: Vec<u64> = (0..10u64)
		.flat_map(|group| pyramid.map(|i| 1_000_000 + (group * 9 + i) * frame))
		.collect();
	live.track.write(sps_frame(SPS_PYRAMID, order[0], true)).unwrap();
	export.next().await.unwrap().unwrap();
	let mut blocks = 0;
	let mut count = |chunk: Bytes| {
		let mut cursor = Cursor::new(chunk);
		blocks += WebmIterator::new(&mut cursor, &[])
			.filter(|tag| matches!(tag, Ok(MatroskaSpec::SimpleBlock(_))))
			.count();
	};
	for (index, &pts) in order.iter().enumerate().skip(1) {
		tokio::time::advance(Duration::from_micros(frame)).await;
		live.track.write(sps_frame(SPS_PYRAMID, pts, index % 9 == 0)).unwrap();
		while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
			count(chunk.unwrap().unwrap());
		}
	}
	drop(live.track.finish().unwrap());
	live.catalog.finish().unwrap();
	while let Some(chunk) = export.next().await.unwrap() {
		count(chunk);
	}
	assert_eq!(blocks, order.len());
}

/// Live B-frames of 720p H.264 High at level 3.1 that declare no timing, paced at 25 fps behind a
/// 100 ms delay: the decode clock holds each picture until the level's five follow it, 200 ms, so
/// a picture is released two delays after it was read. Judged by its release, the opening keyframe
/// and every picture after it stay on time, starting a second in or at zero, where the opening
/// pictures decode before the timeline's start.
#[tokio::test(start_paused = true)]
async fn paced_untimed_video_keeps_every_frame_behind_a_short_delay() {
	for start in [1_000_000, 0] {
		paced_untimed_video(start).await;
	}
}

async fn paced_untimed_video(start: u64) {
	use std::time::Duration;
	let frame = 40_000;
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.codec = ::hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: true,
		}
		.into();
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
		config.framerate = None;
	}
	let delay = Duration::from_millis(100);
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(Duration::ZERO);
	let pyramid = [0, 4, 2, 1, 3, 8, 6, 5, 7];
	let order: Vec<u64> = (0..10u64)
		.flat_map(|group| pyramid.map(|i| start + (group * 9 + i) * frame))
		.collect();
	let mut blocks = 0;
	let mut count = |chunk: Bytes| {
		let mut cursor = Cursor::new(chunk);
		blocks += WebmIterator::new(&mut cursor, &[])
			.filter(|tag| matches!(tag, Ok(MatroskaSpec::SimpleBlock(_))))
			.count();
	};
	for (index, &pts) in order.iter().enumerate() {
		if index > 0 {
			tokio::time::advance(Duration::from_micros(frame)).await;
		}
		live.track.write(video_frame(pts, index % 9 == 0)).unwrap();
		tokio::task::yield_now().await;
		while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
			count(chunk.unwrap().unwrap());
		}
	}
	drop(live.track.finish().unwrap());
	live.catalog.finish().unwrap();
	while let Some(chunk) = export.next().await.unwrap() {
		count(chunk);
	}
	assert_eq!(blocks, order.len(), "starting at {start}");
}

/// Untimed High video beside audio, behind a 100 ms delay, whose opening keyframe is read just as
/// the acquisition the audio began reaches its two-delay deadline: the export sees the decode clock
/// holding that keyframe before it ends the acquisition, so it waits for the keyframe's release
/// rather than anchoring on the audio and judging every picture late.
#[tokio::test(start_paused = true)]
async fn untimed_video_read_at_the_acquisition_deadline_keeps_every_frame() {
	use crate::support::media::{Live, PPS, SPS, raw_frame, video_frame};
	use ::hang::catalog::{AAC, AudioConfig, Container};
	use std::time::Duration;
	let frame = 40_000;
	let delay = Duration::from_millis(100);
	let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
	config.description = Some(Bytes::from_static(&[0x11, 0x90]));
	config.container = Container::Legacy;
	let mut live = Live::audio(config);
	let mut video = live.add_track(".avc1", |catalog, name| {
		let mut config = ::hang::catalog::VideoConfig::new(::hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
		config.container = Container::Legacy;
		config.description =
			Some(crate::support::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(Duration::ZERO);
	// The header declares both tracks from the catalog alone.
	export.next().await.unwrap().unwrap();
	let mut blocks = 0;
	let mut count = |chunk: Bytes| {
		let mut cursor = Cursor::new(chunk);
		blocks += WebmIterator::new(&mut cursor, &[])
			.filter(|tag| matches!(tag, Ok(MatroskaSpec::SimpleBlock(_))))
			.count();
	};
	let pyramid = [0, 4, 2, 1, 3, 8, 6, 5, 7];
	// The video starts two delays, five frames, into the audio.
	let lead = 2 * delay.as_micros() as u64 / frame;
	let pictures: Vec<u64> = (0..4u64)
		.flat_map(|group| pyramid.map(|i| 1_000_000 + (lead + group * 9 + i) * frame))
		.collect();
	let ticks = lead + pictures.len() as u64;
	for tick in 0..ticks {
		if tick > 0 {
			tokio::time::advance(Duration::from_micros(frame)).await;
		}
		live.track
			.write(raw_frame(1_000_000 + tick * frame, b"audio", true))
			.unwrap();
		if let Some(index) = tick.checked_sub(lead) {
			let index = index as usize;
			video
				.write(video_frame(pictures[index], index.is_multiple_of(9)))
				.unwrap();
		}
		tokio::task::yield_now().await;
		while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
			count(chunk.unwrap().unwrap());
		}
	}
	drop(live.track.finish().unwrap());
	let _finished = video.finish().unwrap();
	live.catalog.finish().unwrap();
	while let Some(chunk) = export.next().await.unwrap() {
		count(chunk);
	}
	assert_eq!(blocks, ticks as usize + pictures.len());
}

/// One untimed 720p High keyframe behind a 100 ms delay, then silence from a source that stays
/// open, as a static screen share's encoder sends nothing: the decode clock holding it for the
/// level's five pictures finds it overdue on its own timer, so it goes out rather than waiting
/// for pictures that never come.
#[tokio::test(start_paused = true)]
async fn untimed_video_held_for_reordering_goes_out_through_silence() {
	use std::time::Duration;
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.codec = ::hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: true,
		}
		.into();
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
		config.framerate = None;
	}
	let delay = Duration::from_millis(100);
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(Duration::ZERO);
	live.track.write(video_frame(1_000_000, true)).unwrap();
	// The header, declared once the keyframe carries the codec config.
	export.next().await.unwrap().unwrap();
	let silence = Duration::from_secs(10);
	let cluster = kio::clock::timeout(silence, export.next())
		.await
		.expect("the keyframe went out through the silence")
		.unwrap()
		.expect("the export continues");
	let blocks = WebmIterator::new(&mut Cursor::new(cluster), &[])
		.filter(|tag| matches!(tag, Ok(MatroskaSpec::SimpleBlock(_))))
		.count();
	assert_eq!(blocks, 1);
}

/// An untimed keyframe held by a picture-counting clock still settles through silence after a
/// catalog update refreshes timing fields (clearing the cached bound).
#[tokio::test(start_paused = true)]
async fn untimed_video_held_for_reordering_settles_when_catalog_adds_timing() {
	use std::time::Duration;
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.codec = ::hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: true,
		}
		.into();
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
		config.framerate = None;
	}
	let delay = Duration::from_millis(100);
	let mut export = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(Duration::ZERO);
	live.track.write(video_frame(1_000_000, true)).unwrap();
	// Emit the header, then poll once so the keyframe enters the picture-counting clock.
	export.next().await.unwrap().unwrap();
	assert!(export.poll_next(&kio::Waiter::noop()).is_pending());

	// A catalog timing edit clears `track.reorder`; recomputing the bound must keep the held
	// keyframe settling on its silence timer instead of leaving `track.reorder` unset.
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.framerate = Some(30.0);
	}
	let cluster = kio::clock::timeout(Duration::from_secs(10), export.next())
		.await
		.expect("the timing update kept the held keyframe settling")
		.unwrap()
		.expect("the export continues");
	let blocks = WebmIterator::new(&mut Cursor::new(cluster), &[])
		.filter(|tag| matches!(tag, Ok(MatroskaSpec::SimpleBlock(_))))
		.count();
	assert_eq!(blocks, 1);
}

/// Every track states its language, since an omitted one means English, and the exact tag survives.
#[tokio::test(start_paused = true)]
async fn languages_round_trip() {
	for (lang, language, ietf, restored) in [
		(Some("en"), "eng", Some("en"), Some("en")),
		(Some("es"), "spa", Some("es"), Some("es")),
		(Some("es-419"), "spa", Some("es-419"), Some("es-419")),
		(Some("fr-CA"), "fre", Some("fr-CA"), Some("fr-CA")),
		(Some("x-dub"), "und", Some("x-dub"), Some("x-dub")),
		(Some("not a tag"), "und", None, None),
		(None, "und", None, None),
	] {
		let mut live = Live::avc3();
		let mut audio = add_aac(&mut live);
		live.catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.get_mut(audio.name())
			.unwrap()
			.lang = lang.map(str::to_owned);
		live.track.write(video_frame(0, true)).unwrap();
		audio.write(raw_frame(0, b"aac", true)).unwrap();
		let mut exporter = moq_mux::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
		let mkv = drain_now(&mut exporter).await.unwrap();

		let stated: Vec<_> = track_entries(&mkv)
			.into_iter()
			.map(|fields| {
				let language = fields.iter().find_map(|field| match field {
					MatroskaSpec::Language(v) => Some(v.clone()),
					_ => None,
				});
				let ietf = fields.iter().find_map(|field| match field {
					MatroskaSpec::LanguageIETF(v) => Some(v.clone()),
					_ => None,
				});
				(language.expect("a stated language"), ietf)
			})
			.collect();
		let audio = (language.to_string(), ietf.map(str::to_owned));
		assert_eq!(stated, [("und".to_string(), None), audio], "{lang:?}");

		let catalog = reimport(&mkv);
		let config = catalog.audio.renditions.values().next().unwrap();
		assert_eq!(config.lang.as_deref(), restored, "{lang:?}");
	}
}

/// How many media frames `out`, cut from the middle of an export, holds.
fn media_count(out: &[u8]) -> usize {
	out.windows(LateVideo::AUDIO.len())
		.filter(|part| *part == LateVideo::AUDIO)
		.count()
}

/// An export from the start waits for video on its way instead of running its audio ahead, and
/// writes every frame of both in decode order.
#[tokio::test(start_paused = true)]
async fn from_the_start_audio_waits_for_late_video() {
	let mut late = LateVideo::new().await;
	late.catalog.finish().unwrap();
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(from_start());
	let seen = late_video(&mut export, &late, &[5, 1, 100]).await;
	assert_eq!(seen[0], [], "the video has yet to arrive");
	for (step, groups) in [(1, 5), (2, 6)] {
		let last = seen[step].last().unwrap().1;
		assert!(last <= groups * 1000, "{groups} s of video arrived, not {last} ms");
		assert!(
			last >= groups * 1000 - 100,
			"{groups} s of video arrived, only {last} ms went out"
		);
	}
	let all = seen.last().unwrap();
	assert!(all.is_sorted_by_key(|(_, at)| *at), "out of decode order: {all:?}");
	let count = |video| all.iter().filter(|(kind, _)| *kind == video).count() as u64;
	assert_eq!(count(true), LateVideo::SECONDS * LateVideo::RATE);
	assert_eq!(count(false), LateVideo::SECONDS * LateVideo::AUDIO_RATE);
	assert!(export.next().await.unwrap().is_none(), "the recording ended");
}

/// Joining live without a delay never waits for the other track.
#[tokio::test(start_paused = true)]
async fn a_zero_delay_waits_for_no_other_track() {
	let late = LateVideo::new().await;
	let delay = moq_mux::container::Delay::default()
		.with_min(Duration::ZERO)
		.with_max(Duration::ZERO);
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(delay);
	let seen = late_video(&mut export, &late, &[]).await;
	assert!(!seen[0].is_empty(), "the audio went out alone");
}

/// A rendition the catalog disables holds nothing back, though its media never arrived.
#[tokio::test(start_paused = true)]
async fn a_disabled_track_holds_nothing_back() {
	let mut late = LateVideo::new().await;
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(from_start());
	assert_eq!(late_video(&mut export, &late, &[]).await[0], []);
	for config in late.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.enabled = false;
	}
	let audio = media_count(&drain_ready(&mut export).await);
	assert_eq!(audio as u64, LateVideo::SECONDS * LateVideo::AUDIO_RATE);
}

/// Live video gone quiet at its live edge, with frames sent or none ever, holds nothing back, read
/// in-process or across a session.
#[tokio::test(start_paused = true)]
async fn an_idle_live_track_holds_nothing_back() {
	for (sent, linked) in [(0, false), (0, true), (45, false), (45, true)] {
		let mut moving = Moving::new();
		let mut audio = moving.add_audio();
		for index in 0..sent {
			moving.a.write(marked_frame(index, 0xb1)).unwrap();
		}
		let (_link, source) = match linked {
			true => {
				let (link, source) = moving.linked().await;
				(Some(link), source)
			}
			false => (None, moving.source().await),
		};
		let catalog = source
			.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut export = Export::new(source, catalog).with_delay(from_start());
		drain_ready(&mut export).await;
		for index in 0..20 {
			audio
				.write(raw_frame(1_500_000 + index * 100_000, LateVideo::AUDIO, true))
				.unwrap();
			let chunk = kio::clock::timeout(Duration::from_millis(1), export.next()).await;
			assert!(
				chunk.is_ok(),
				"audio frame {index} waited on video that sent {sent}, linked: {linked}"
			);
			kio::clock::sleep(Duration::from_millis(100)).await;
		}
	}
}

/// Audio waits for the B-frames of its time their decode clock holds, whether sent as they play or
/// in bursts further apart than a clock may hold them.
#[tokio::test(start_paused = true)]
async fn from_the_start_live_audio_waits_for_held_video() {
	for sent in [(0, 1), (1000, 1), (0, 20), (1000, 20)] {
		let (mut moving, mut audio) = Moving::reordering();
		let mut export = Export::new(moving.source().await, moving.catalog_stream().await).with_delay(from_start());
		let next = async || export.next().await.unwrap().unwrap();
		let out = moving.send_reordered(&mut audio, sent, next).await;
		let times = media_times(&out);
		assert_eq!(times.len(), 80, "{sent:?}");
		// Each picture decodes no later than the audio sent with it.
		let mut ahead = 0;
		for (video, _) in &times {
			ahead += if *video { 1 } else { -1 };
			assert!(ahead >= 0, "{sent:?}, audio passed video: {times:?}");
		}
	}
}

/// Late video splits no clusters: audio never runs further ahead than a block can reach, so each
/// cluster still opens on its video's keyframe.
#[tokio::test(start_paused = true)]
async fn late_video_keeps_a_cluster_per_group() {
	let mut late = LateVideo::new().await;
	late.catalog.finish().unwrap();
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(from_start());
	let mut out = drain_ready(&mut export).await;
	for _ in 0..4 {
		late.link.admit(10);
		out.extend(drain_ready(&mut export).await);
	}
	let starts: Vec<u64> = clusters(&out).iter().map(|(start, _)| *start).collect();
	assert_eq!(starts, (0..LateVideo::SECONDS).map(|at| at * 1000).collect::<Vec<_>>());
}
