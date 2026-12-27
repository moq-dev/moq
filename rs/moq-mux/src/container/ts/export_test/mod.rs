//! Tests for the MPEG-TS exporter.
//!
//! AAC audio is framed as ADTS (MP2/AC-3 pass through as whole frames); video
//! is normalized to length-prefixed NALU by
//! `ExportSource` and rewritten to Annex-B by the muxer (re-injecting the
//! parameter sets on keyframes). These build a synthetic broadcast, export to
//! TS, and re-parse with the `mpeg2ts` reader.

pub(crate) use crate::test_support::ts_export::*;
use std::io::{Cursor, Write};
use std::time::Duration;

use crate::container::test_util::Lazy;

use super::fixture::{clock_field, length_prefixed, pes_bare, pes_with};

use bytes::{Bytes, BytesMut};
use hang::catalog::{AAC, AudioCodec, AudioConfig, Container, H264, VideoConfig};
use mpeg2ts::es::StreamType;
use mpeg2ts::pes::{PesPacketReader, ReadPesPacket};
use mpeg2ts::ts::{ReadTsPacket, TsPacketReader, TsPayload};

use crate::catalog::hang::Wire as HangWire;
use crate::codec::h264::fixtures::{SPS_IPB, SPS_PYRAMID};
use crate::container::Container as _;
use crate::container::ts::export::PCR_INTERVAL;
use crate::container::ts::{Export, catalog as tscat, stats};
use crate::container::{Frame, Kind, Producer};
use moq_net::Timestamp;

mod audio;
mod clock;
mod cut_returns;
mod decode_order;
mod export_stats;
mod follow;
mod interleave;
mod late_join;
mod mux_padding;
mod passthrough;
mod placed;
mod renditions;
mod returns;
mod selection;
mod service_info;
mod stitch;
mod tables;
mod video;

const SC: &[u8] = &[0, 0, 0, 1];

// libklvanc public-sample SCTE-35 cue: splice_info_section, table_id 0xFC, 30 bytes.
pub(super) const CUE: &[u8] = &[
	0xfc, 0x30, 0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xf0, 0x0a, 0x05, 0x00, 0x00, 0x2b, 0xb4, 0x7f,
	0xdf, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xad, 0x25, 0xe8, 0x39,
];

/// Concatenate NALs into an Annex-B buffer (4-byte start code before each).
fn annexb(nals: &[&[u8]]) -> Bytes {
	let mut buf = BytesMut::new();
	for nal in nals {
		buf.extend_from_slice(SC);
		buf.extend_from_slice(nal);
	}
	buf.freeze()
}

async fn drain(consumer: moq_net::broadcast::Consumer) -> BytesMut {
	drain_with(
		open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
			.await
			.unwrap(),
	)
	.await
}

/// `drain` for an exporter built with an explicit catalog extension.
pub(super) async fn drain_with<S: crate::catalog::Stream>(exporter: Export<S>) -> BytesMut
where
	S::Ext: tscat::Catalog,
{
	drain_stats(exporter).await.0
}

/// `drain_with`, also returning the exporter's stats once drained.
async fn drain_stats<S: crate::catalog::Stream>(exporter: Export<S>) -> (BytesMut, super::stats::Export)
where
	S::Ext: tscat::Catalog,
{
	let mut exporter = exporter.with_replay();
	let mut out = BytesMut::new();
	// `while let Ok` stops on the first timeout (`Pending`: no more output).
	while let Ok(res) = kio::clock::timeout(DRAIN, exporter.next()).await {
		let Some(frame) = res.expect("exporter error") else {
			break;
		};
		out.extend_from_slice(&frame.payload);
	}
	(out, exporter.stats())
}

/// Re-parse a TS byte stream: assert the single video stream type, that the
/// keyframe carries random-access + PCR in an unbounded PES, and return the
/// reassembled Annex-B elementary stream.
fn reassemble_video(ts: &[u8], expected_stream_type: StreamType) -> Vec<u8> {
	let mut reader = TsPacketReader::new(Cursor::new(ts));
	let mut video_pid = None;
	let mut saw_random_access = false;
	let mut saw_pcr = false;
	let mut reassembled: Vec<u8> = Vec::new();
	let mut unbounded = false;

	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::Pmt(pmt)) => {
				assert_eq!(pmt.es_info.len(), 1);
				assert_eq!(pmt.es_info[0].stream_type, expected_stream_type);
				video_pid = Some(pmt.es_info[0].elementary_pid);
			}
			Some(TsPayload::PesStart(pes)) => {
				// The first packet of a keyframe must signal random access.
				if let Some(af) = &packet.adaptation_field {
					saw_random_access |= af.random_access_indicator;
				}
				unbounded = pes.pes_packet_len == 0;
				reassembled.extend_from_slice(&pes.data);
			}
			Some(TsPayload::PesContinuation(bytes)) => reassembled.extend_from_slice(&bytes),
			// The clock rides adaptation-field-only packets on the PCR PID.
			None => saw_pcr |= packet.adaptation_field.as_ref().is_some_and(|af| af.pcr.is_some()),
			_ => {}
		}
	}

	assert!(video_pid.is_some(), "missing video PMT entry");
	assert!(saw_random_access, "keyframe should set random_access_indicator");
	assert!(saw_pcr, "PCR pid should carry the clock");
	assert!(unbounded, "video PES should be unbounded");
	reassembled
}

/// A broadcast of one H.264 rendition declaring `reorder`, with a group of `stamps` (ms, in
/// decode order) for each entry, exported as a recording.
/// The producers stay alive with the export, so it reads the retained tracks.
pub(super) async fn export_declared(reorder: u8, groups: &[&[u64]]) -> (Export<crate::catalog::Consumer>, impl Sized) {
	let mut config = VideoConfig::new(H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1f,
		in_band: true,
	});
	config.reorder = Some(reorder);
	export_video(config, groups).await
}

/// [`export_declared`] for a rendition declaring `config`, whose SPS declares no VUI.
async fn export_video(config: VideoConfig, groups: &[&[u64]]) -> (Export<crate::catalog::Consumer>, impl Sized) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert("video".into(), config);
	let format = HangWire::legacy(Kind::Video);
	// Appended, so each group follows on from the one before with nothing between.
	for stamps in groups {
		let mut group = Lazy::new(&track);
		let frames: Vec<_> = stamps
			.iter()
			.enumerate()
			.map(|(index, &ms)| Frame {
				timestamp: Timestamp::from_millis(ms).unwrap(),
				decode: None,
				duration: None,
				keyframe: index == 0,
				payload: if index == 0 {
					annexb(&[SPS, PPS, &[0x65, 0xab, 0xcd]])
				} else {
					annexb(&[&[0x41, 0xab, 0xcd]])
				},
			})
			.collect();
		format.write(&mut group.writer(), &frames).unwrap();
		group.finish().unwrap();
	}
	let track = track.finish().unwrap();
	let export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	(export, (broadcast, catalog, track))
}

/// A 32 kb/s 48 kHz 2/0 AC-3 sync frame: 128 bytes, 1,536 samples (32 ms).
fn ac3_sync() -> Vec<u8> {
	let mut sync = vec![0x0b, 0x77, 0x00, 0x00, 0x00, 0x40, 0x40];
	sync.resize(128, 0x00);
	sync
}

/// [`ac3_sync`] with its body filled with `k + 1`, so frames tell apart.
fn ac3_frame(k: u8) -> Vec<u8> {
	let mut frame = ac3_sync();
	frame[7..].fill(k + 1);
	frame
}

/// Subscribe to a track and read every retained frame payload it holds.
async fn read_frames(consumer: &moq_net::broadcast::Consumer, name: &str, kind: Kind) -> Vec<Vec<u8>> {
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(RECORDING_MAX_AGE),
				},
			)]),
		)
		.await
		.unwrap();
	let mut reader = crate::container::Consumer::new(track, HangWire::legacy(kind));
	let mut frames = Vec::new();
	while let Ok(res) = kio::clock::timeout(Duration::from_millis(50), reader.read_frame()).await {
		let Some(frame) = res.unwrap() else { break };
		frames.push(frame.payload.to_vec());
	}
	frames
}

/// Find the SCTE-35 verbatim stream (stream_type 0x86) in a catalog snapshot. A
/// clip may carry other undecoded streams verbatim, so select by type, not order.
fn scte_track(snap: &crate::catalog::hang::Catalog<tscat::Ext>) -> Option<String> {
	snap.ext
		.mpegts
		.tracks
		.iter()
		.find(|(_, t)| t.verbatim.as_ref().is_some_and(|v| v.stream_type == 0x86))
		.map(|(name, _)| name.clone())
}

/// Subscribe to a cue track and read every retained `splice_info_section` it holds.
async fn read_cues(consumer: &moq_net::broadcast::Consumer, name: &str) -> Vec<(Vec<u8>, Timestamp)> {
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(RECORDING_MAX_AGE),
				},
			)]),
		)
		.await
		.unwrap();
	let mut reader = crate::container::Consumer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let mut cues = Vec::new();
	while let Ok(res) = kio::clock::timeout(Duration::from_millis(50), reader.read_frame()).await {
		let Some(frame) = res.unwrap() else { break };
		cues.push((frame.payload.to_vec(), frame.timestamp));
	}
	cues
}

/// Count payload-bearing TS packets on `pid`, excluding its standalone clock packets.
fn count_pid(frames: &[Frame], pid: u16) -> usize {
	frames
		.iter()
		.flat_map(|f| f.payload.as_chunks::<188>().0.iter())
		.filter(|p| p[3] & 0x10 != 0 && ((((p[1] & 0x1f) as u16) << 8) | p[2] as u16) == pid)
		.count()
}

/// A `mpegts`-extension exporter over an announced broadcast.
async fn export_of(consumer: &moq_net::broadcast::Consumer) -> Export<crate::catalog::Consumer<tscat::Ext>> {
	open_ts(
		crate::source::announced(consumer).await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap()
	.with_replay()
}

fn publish_sdt(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut crate::catalog::Producer<tscat::Ext>,
) -> moq_net::track::Producer {
	publish_sdt_within(broadcast, catalog, Duration::from_secs(2))
}

/// An SDT declaring `limit` as its repetition interval.
fn publish_sdt_within(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut crate::catalog::Producer<tscat::Ext>,
	limit: Duration,
) -> moq_net::track::Producer {
	publish_sdt_sections(broadcast, catalog, limit, &[&[0xaa; 8]])
}

/// [`publish_sdt_within`] of a section for each of `bodies`.
pub(super) fn publish_sdt_sections(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut crate::catalog::Producer<tscat::Ext>,
	limit: Duration,
	bodies: &[&[u8]],
) -> moq_net::track::Producer {
	let last = bodies.len() as u8 - 1;
	let sections = (0..)
		.zip(bodies)
		.map(|(number, body)| make_long_section(0x42, 1, 0, number, last, body));
	let sections: Vec<u8> = sections.flatten().collect();
	let mut track = broadcast.create_track("0x0011-0x42.si", timed()).unwrap();
	track
		.write_frame(moq_net::frame::Frame::new(Timestamp::ZERO, Bytes::from(sections)))
		.unwrap();
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.si
		.entry(0x0011)
		.or_default()
		.insert(
			0x42,
			tscat::SiEntry {
				track: track.name().to_string(),
				interval: Some(limit),
				..Default::default()
			},
		);
	track
}

/// One keyframe, then frames at 40ms displayed and emitted in decode order as IPBB quads, with
/// an SDT beside them and `sps` in the avcC: the output and its discontinuity count.
async fn export_reordered_with_sdt(sps: &'static [u8]) -> (Vec<Frame>, u64) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(sps)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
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
		guard.video.renditions.insert(name, cfg);
	}
	let _sdt = publish_sdt(&mut broadcast, &mut catalog);

	// One group, one keyframe: the PSI has no keyframe boundary to hide behind, so what
	// is counted below is the interval cadence alone. 125 frames at 40ms displayed,
	// emitted in decode order as IPBB quads, so every fourth timestamp jumps 120ms ahead
	// and the next two step back behind it.
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 300));
	let mut slice = vec![0x41u8];
	slice.extend(std::iter::repeat_n(0xCD, 200));
	for quad in 0..32u64 {
		for offset in [0, 3, 1, 2] {
			let index = quad * 4 + offset;
			if index >= 125 {
				continue;
			}
			let keyframe = index == 0;
			producer
				.write(Frame {
					timestamp: Timestamp::from_micros(index * 40_000).unwrap(),
					decode: None,
					duration: None,
					payload: length_prefixed(&[if keyframe { idr.as_slice() } else { slice.as_slice() }]),
					keyframe,
				})
				.unwrap();
		}
	}

	let mut export = export_of(&consumer).await;
	let out = drain_frames(&mut export).await;
	(out, export.discontinuity())
}

/// 48 kHz AAC, 1024 samples per frame.
const AUDIO_US: u64 = 21_333;
/// Audio frames per group, roughly matching the video group duration.
const AUDIO_GROUP: u64 = 28;
/// Video-frame ticks to produce, and the tick the second exporter joins at.
const TICKS: u64 = 150;
const JOIN: u64 = 75;

/// Pull every frame an exporter can render right now, like `drain` but keeping the frames
/// whole (this compares them one by one, not as one byte stream).
async fn drain_frames<S: crate::catalog::Stream>(export: &mut Export<S>) -> Vec<Frame>
where
	S::Ext: tscat::Catalog,
{
	let mut out = Vec::new();
	loop {
		out.extend(poll_frames(export));
		// Run the paused clock only as far as the next frame due, so a test that writes
		// more afterwards is still on time for it.
		if let Some(deadline) = export.next_due() {
			kio::clock::sleep_until(deadline).await;
			continue;
		}
		match kio::clock::timeout(Duration::from_millis(10), export.next()).await {
			Ok(Ok(Some(frame))) => out.push(frame),
			Ok(Ok(None)) => break,
			Err(_) if export.next_due().is_none() => break,
			Err(_) => {}
			Ok(Err(err)) => panic!("exporter error: {err}"),
		}
	}
	out
}

/// How many access units the stream carries: one a PES, or each ADTS frame of an AAC PES.
fn access_units(frames: &[Frame]) -> usize {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = PesPacketReader::new(TsPacketReader::new(Cursor::new(bytes)));
	let mut units = 0;
	while let Some(pes) = reader.read_pes_packet().unwrap() {
		let mut data = &pes.data[..];
		if !(data.len() > 6 && data[0] == 0xff && data[1] & 0xf0 == 0xf0) {
			units += 1;
			continue;
		}
		while data.len() > 6 {
			let len = usize::from(data[3] & 3) << 11 | usize::from(data[4]) << 3 | usize::from(data[5] >> 5);
			data = &data[len.clamp(7, data.len())..];
			units += 1;
		}
	}
	units
}

/// Every PCR in `ts`: its packet index and value in system clock ticks, unwrapped.
pub(super) fn pcr_positions(ts: &[u8]) -> Vec<(usize, u64)> {
	const WRAP: u64 = (1 << 33) * 300;
	let mut out: Vec<(usize, u64)> = Vec::new();
	for (index, packet) in ts.chunks(188).enumerate() {
		if packet[3] & 0x20 != 0 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
			let base = (u64::from(packet[6]) << 25)
				| (u64::from(packet[7]) << 17)
				| (u64::from(packet[8]) << 9)
				| (u64::from(packet[9]) << 1)
				| (u64::from(packet[10]) >> 7);
			let mut pcr = base * 300 + ((u64::from(packet[10] & 1) << 8) | u64::from(packet[11]));
			if let Some(&(_, last)) = out.last() {
				pcr = last + (pcr + WRAP - last % WRAP) % WRAP;
			}
			out.push((index, pcr));
		}
	}
	out
}

/// The PTS of each picture on the BBB fixtures' video PID, in milliseconds after the first.
fn video_pts(ts: &[u8]) -> Vec<u64> {
	let mut first = None;
	let starts =
		ts.as_chunks::<188>().0.iter().filter(|packet| {
			(u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2])) == 0x100 && packet[1] & 0x40 != 0
		});
	starts
		.map(|packet| {
			let start = if packet[3] & 0x20 != 0 {
				5 + usize::from(packet[4])
			} else {
				4
			};
			let pts = &packet[start + 9..start + 14];
			let pts = (u64::from(pts[0] >> 1 & 7) << 30)
				| (u64::from(pts[1]) << 22)
				| (u64::from(pts[2] >> 1) << 15)
				| (u64::from(pts[3]) << 7)
				| u64::from(pts[4] >> 1);
			// The export's microseconds round to the nearest tick.
			let since = (pts + (1 << 33) - *first.get_or_insert(pts)) % (1 << 33);
			(since + 45) / 90
		})
		.collect()
}

/// `(PTS, DTS)` of every video PES start presented within `range`, in transport order.
fn video_timing(frames: &[Frame], range: impl std::ops::RangeBounds<Timestamp>) -> Vec<(u64, Option<u64>)> {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut out = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::PesStart(pes)) = packet.payload
			&& (mpeg2ts::es::StreamId::VIDEO_MIN..=mpeg2ts::es::StreamId::VIDEO_MAX)
				.contains(&pes.header.stream_id.as_u8())
		{
			let pts = pes.header.pts.expect("video PES carried no PTS").as_u64();
			if range.contains(&Timestamp::from_micros(pts * 1_000 / 90).unwrap()) {
				out.push((pts, pes.header.dts.map(|t| t.as_u64())));
			}
		}
	}
	out
}

/// In transport order, every PES unit decodes at or after the last PCR preceding it, and the
/// clock only steps back where a PCR signals a new time base.
fn assert_decodes_after_the_clock(frames: &[Frame]) {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut last_pcr = None;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(af) = packet.adaptation_field.as_ref()
			&& let Some(pcr) = af.pcr
		{
			let pcr = pcr.as_u64() / 300;
			if let Some(last) = last_pcr {
				assert!(
					after(pcr, last) || af.discontinuity_indicator,
					"the clock steps back from {last} to {pcr} without a discontinuity"
				);
			}
			last_pcr = Some(pcr);
		}
		if let Some(TsPayload::PesStart(pes)) = packet.payload
			&& let Some(pcr) = last_pcr
		{
			let pts = pes.header.pts.expect("PES carried no PTS").as_u64();
			let decode = pes.header.dts.map(|t| t.as_u64()).unwrap_or(pts);
			assert!(
				decode == pcr || after(decode, pcr),
				"unit decodes at {decode}, before the clock at {pcr}"
			);
		}
	}
}

/// A same-program clock jump flags only its first PCR.
fn assert_skip_discontinuity(frames: &[Frame], count: usize) {
	assert_eq!(
		count_discontinuity(frames),
		count,
		"only one PCR per clock jump is flagged"
	);
	assert!(
		pats(frames).iter().all(|&(version, _)| version == 0),
		"the PAT keeps its version"
	);
	assert!(
		pmts(frames).iter().all(|(version, _)| *version == 0),
		"the PMT keeps its version"
	);
	let mut health = super::health::Health::default();
	let mut continuity = super::health::Multiplex::default();
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(&ts));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			health.pcr_pid(pmt.pcr_pid.map(|pid| pid.as_u16()));
			break;
		}
	}
	let start = kio::clock::Instant::now();
	let mut count = 0;
	for packet in ts.as_chunks::<188>().0 {
		if packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0 {
			assert_ne!(packet[5] & 0x10, 0, "a clock jump flags only a PCR packet");
		}
		let continuation = continuity.packet(packet);
		// Feed the PCR samples as a uniform synthetic stream to grade their values.
		// VBR packet density cannot supply a constant byte rate for health extrapolation.
		if super::import::pcr(packet).is_some() {
			count += 1;
			health.packet(packet, continuation, super::health::At { count, arrival: start });
		}
	}

	let mut stats = stats::Snapshot::default();
	health.errors().report(&mut stats);
	assert_eq!(stats.pcr_discontinuity_indicator_error, 0, "no unflagged PCR jump");
	assert_eq!(stats.pcr_repetition_error, 0, "no unflagged gap after the flagged PCR");
}

/// Count the PES packets across `frames`.
fn pes_count(frames: &[Frame]) -> usize {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut count = 0;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if matches!(packet.payload, Some(TsPayload::PesStart(_))) {
			count += 1;
		}
	}
	count
}

/// Pull frames until the export ends, returning them and how it ended.
async fn drain_to_end<S: crate::catalog::Stream>(export: &mut Export<S>) -> (Vec<Frame>, crate::Result<()>)
where
	S::Ext: tscat::Catalog,
{
	let mut out = Vec::new();
	loop {
		match kio::clock::timeout(DRAIN, export.next())
			.await
			.expect("the export ends")
		{
			Ok(Some(frame)) => out.push(frame),
			Ok(None) => return (out, Ok(())),
			Err(err) => return (out, Err(err)),
		}
	}
}

/// Write one 25 fps video frame at `ms`, a keyframe opening a group every fifth.
fn write_h264(producer: &mut Producer<HangWire>, ms: u64) {
	let keyframe = ms.is_multiple_of(200);
	if keyframe && ms > 0 {
		producer.cut(None).unwrap();
	}
	let slice = if keyframe { [0x65u8; 64] } else { [0x41u8; 64] };
	producer
		.write(Frame {
			timestamp: Timestamp::from_millis(60_000 + ms).unwrap(),
			decode: None,
			duration: None,
			payload: length_prefixed(&[&slice]),
			keyframe,
		})
		.unwrap();
}

/// Every PAT in `frames`: its version and the PMT PID it lists.
fn pats(frames: &[Frame]) -> Vec<(u8, u16)> {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut out = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pat(pat)) = packet.payload {
			out.push((pat.version_number.as_u8(), pat.table[0].program_map_pid.as_u16()));
		}
	}
	out
}

/// Every PMT in `frames`: its version and the stream types it lists.
fn pmts(frames: &[Frame]) -> Vec<(u8, Vec<StreamType>)> {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut out = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			let types = pmt.es_info.iter().map(|es| es.stream_type).collect();
			out.push((pmt.version_number.as_u8(), types));
		}
	}
	out
}

/// Collect the follower's output during a window that reaches past its buffered media.
async fn drain_follower(follower: &mut super::Follower) -> (Vec<Frame>, Option<crate::Result<()>>) {
	let mut out = Vec::new();
	let until = kio::clock::now().saturating_add(DRAIN);
	loop {
		match kio::clock::timeout_at(until, follower.next()).await {
			Ok(Ok(Some(frame))) => out.push(frame),
			Ok(Ok(None)) => return (out, Some(Ok(()))),
			Ok(Err(err)) => return (out, Some(Err(err))),
			Err(_) => return (out, None),
		}
	}
}

/// The PID of the whole-PES private data track in the tests that place one.
const PLACED_PID: u16 = 0x104;

/// Where a PES went out: the slice it began in, its first byte's offset into the slice, and
/// the bytes in its packets' payloads.
#[derive(Debug)]
struct PlacedOut {
	slice: usize,
	offset: usize,
	bytes: Vec<u8>,
}

/// Every PES on [`PLACED_PID`], reassembled from its packets' payloads.
fn placed_out(slices: &[Frame]) -> Vec<PlacedOut> {
	let mut out: Vec<PlacedOut> = Vec::new();
	for (slice, frame) in slices.iter().enumerate() {
		for (position, packet) in frame.payload.as_chunks::<188>().0.iter().enumerate() {
			let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
			if pid != PLACED_PID {
				continue;
			}
			let start = 4 + if packet[3] & 0x20 != 0 {
				usize::from(packet[4]) + 1
			} else {
				0
			};
			if packet[1] & 0x40 != 0 {
				out.push(PlacedOut {
					slice,
					offset: position * 188 + start,
					bytes: Vec::new(),
				});
			}
			out.last_mut()
				.expect("a continuation before any PES start")
				.bytes
				.extend_from_slice(&packet[start..]);
		}
	}
	out
}
