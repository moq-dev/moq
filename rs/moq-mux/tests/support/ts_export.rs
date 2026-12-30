//! Helpers shared by the `export` tests here and the private ones in `src/container/ts/export_test/`.

use super::PCR_INTERVAL;
use super::ts_fixture::length_prefixed;
use super::ts_reader::{StreamType, TsPacketReader, TsPayload};
use ::hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
use bytes::{Bytes, BytesMut};
use moq_mux::catalog::hang::Wire as HangWire;
use moq_mux::container::ts::Export;
use moq_mux::container::{Frame, Producer, ts as tscat};
use moq_net::Timestamp;
use std::io::Cursor;
use std::time::Duration;

/// Open a media-only export on the default catalog stream.
pub(crate) async fn open_export(
	source: moq_mux::Source,
	delay: Duration,
) -> moq_mux::Result<Export<moq_mux::catalog::Consumer>> {
	let catalog = source.catalog::<()>(Default::default()).await?;
	Ok(Export::new(source, catalog)
		.with_delay(moq_mux::container::export::Delay::Fixed(delay))
		.unwrap())
}

/// Open an export with the MPEG-TS catalog extension and explicit encoding.
pub(crate) async fn open_ts(
	source: moq_mux::Source,
	format: moq_mux::catalog::CatalogFormat,
	delay: Duration,
) -> moq_mux::Result<Export<moq_mux::catalog::Consumer<tscat::Ext>>> {
	let catalog = source.catalog::<tscat::Ext>(format).await?;
	Ok(Export::new(source, catalog)
		.with_delay(moq_mux::container::export::Delay::Fixed(delay))
		.unwrap())
}

/// A millisecond track: the frames written here carry timestamps.
pub(crate) fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Append `payload` to a timed SI track as a group of its own, one unit past the newest start:
/// the export places tables by the media they ride, not their own timestamps, and starts have
/// to increase.
pub(crate) fn write_si(track: &mut moq_net::track::Producer, payload: impl Into<Bytes>) {
	let start = track.largest().map_or(0, |largest| largest.group + 1);
	let scale = track.info().timescale.expect("a timed track");
	track
		.write_frame(moq_net::frame::Frame::new(
			Timestamp::new(start, scale).unwrap(),
			payload.into(),
		))
		.unwrap();
}

// Reusable H.264 parameter-set and slice NALs (NAL type = first byte & 0x1f).
pub(crate) const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];

pub(crate) const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

/// Drive an exporter until it stops producing output, concatenating every chunk.
///
/// The broadcast producers stay alive so the exporter can subscribe to the
/// finished, retained tracks; that means it never reaches a hard end-of-stream,
/// so we pull until a `next()` blocks (`Pending`, surfaced as a timeout under
/// paused time) or the stream ends.
/// A drift budget no test timeline comes close to, so the exporter reads every group.
///
/// The media track's full max age, so an exporter started after publishing
/// can still read every fresh group. These tests write a whole broadcast up front
/// and only then export it, which the
/// exporter's default [`Duration::ZERO`] collapses to the
/// live edge: completeness has to be asked for, exactly as a real recorder does.
pub(crate) const RECORDING_MAX_AGE: Duration = Duration::from_secs(30);

/// How long a drain waits for the next frame: past the recording delay, the mux-ahead
/// window a multiplex rate adds on top of it, and the clip, so the first frame goes out,
/// and then until output stops.
pub(crate) const DRAIN: std::time::Duration = RECORDING_MAX_AGE
	.saturating_mul(3)
	.saturating_add(std::time::Duration::from_secs(1));

pub(crate) fn assert_packet_aligned(ts: &[u8]) {
	assert!(!ts.is_empty(), "no TS output");
	assert_eq!(ts.len() % 188, 0, "output not a whole number of 188-byte packets");
	assert!(
		ts.chunks(188).all(|p| p[0] == 0x47),
		"every packet must start with the sync byte"
	);
}

/// The audio PES timestamps each slice of a stream starts, keyed off the PMT's PID
/// assignments as they stand at that slice.
pub(crate) fn audio_pts_by_slice(frames: &[Frame]) -> Vec<Vec<u64>> {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes.as_slice()));
	let mut audio_pid = None;
	let mut out = Vec::new();
	for frame in frames {
		let mut pts = Vec::new();
		for _ in 0..frame.payload.len() / 188 {
			let packet = reader.read_ts_packet().unwrap().expect("a whole packet");
			match packet.payload {
				Some(TsPayload::Pmt(pmt)) => {
					audio_pid = pmt
						.es_info
						.iter()
						.find(|es| es.stream_type == StreamType::AdtsAac)
						.map(|es| es.elementary_pid);
				}
				Some(TsPayload::PesStart(pes)) if Some(packet.header.pid) == audio_pid => {
					pts.extend(pes.header.pts.map(|pts| pts.as_u64()));
				}
				_ => {}
			}
		}
		out.push(pts);
	}
	out
}

/// Collect PES presentation timestamps per elementary stream (video H.264, audio AAC),
/// keyed off the PMT's PID assignments.
pub(crate) fn collect_pes_pts(ts: &[u8]) -> (Vec<u64>, Vec<u64>) {
	let mut reader = TsPacketReader::new(Cursor::new(ts));
	let (mut video_pid, mut audio_pid) = (None, None);
	let (mut video, mut audio) = (Vec::new(), Vec::new());
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::Pmt(pmt)) => {
				for es in &pmt.es_info {
					match es.stream_type {
						StreamType::H264 => video_pid = Some(es.elementary_pid),
						StreamType::AdtsAac => audio_pid = Some(es.elementary_pid),
						_ => {}
					}
				}
			}
			Some(TsPayload::PesStart(pes)) => {
				if let Some(pts) = pes.header.pts {
					let pid = Some(packet.header.pid);
					if pid == video_pid {
						video.push(pts.as_u64());
					} else if pid == audio_pid {
						audio.push(pts.as_u64());
					}
				}
			}
			_ => {}
		}
	}
	(video, audio)
}

/// `(PTS, DTS)` of every video PES start, in transport (decode) order. Read raw, so a capture
/// that starts before its PMT still counts.
pub(crate) fn video_pes_timing(ts: &[u8]) -> Vec<(u64, u64)> {
	let stamp = |b: &[u8]| {
		u64::from((b[0] >> 1) & 7) << 30
			| u64::from(b[1]) << 22
			| u64::from(b[2] >> 1) << 15
			| u64::from(b[3]) << 7
			| u64::from(b[4] >> 1)
	};
	let mut out = Vec::new();
	for packet in ts.as_chunks::<188>().0 {
		if packet[1] & 0x40 == 0 || packet[3] & 0x10 == 0 {
			continue;
		}
		let start = 4 + if packet[3] & 0x20 != 0 {
			usize::from(packet[4]) + 1
		} else {
			0
		};
		let Some(pes) = packet.get(start..).filter(|pes| pes.len() >= 19) else {
			continue;
		};
		if pes[..3] != [0, 0, 1] || !(0xe0..=0xef).contains(&pes[3]) || pes[7] & 0x80 == 0 {
			continue;
		}
		let pts = stamp(&pes[9..14]);
		let dts = if pes[7] & 0x40 != 0 { stamp(&pes[14..19]) } else { pts };
		out.push((pts, dts));
	}
	out
}

/// Build a well-formed long-form section: the full generic header (extension,
/// current version, `number` of `last`), then `body` and a valid CRC-32/MPEG-2.
/// The SI store buffers a sub-table until its generation completes, so the header
/// fields must be coherent.
pub(crate) fn make_long_section(table_id: u8, ext: u16, version: u8, number: u8, last: u8, body: &[u8]) -> Vec<u8> {
	let section_length = 5 + body.len() + 4;
	let mut s = vec![
		table_id,
		0xb0 | ((section_length >> 8) as u8 & 0x0f),
		(section_length & 0xff) as u8,
		(ext >> 8) as u8,
		(ext & 0xff) as u8,
		0xc0 | (version << 1) | 0x01,
		number,
		last,
	];
	s.extend_from_slice(body);
	let crc = crc::Crc::<u32>::new(&crc::CRC_32_MPEG_2).checksum(&s);
	s.extend_from_slice(&crc.to_be_bytes());
	s
}

/// The newest snapshot group of an SI track: its start, and its frames' payloads.
///
/// An SI track keeps the default zero max age: a superseded snapshot is stale at once, so only
/// the newest is served, and a test checks an earlier revision's snapshot right after cutting
/// it. Without a program clock to place them, its groups start at zero and a unit apart, so the
/// start counts the cuts before it.
pub(crate) async fn newest_si_group(consumer: &moq_net::broadcast::Consumer, name: &str) -> (u64, Vec<Bytes>) {
	let mut track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut group = track.recv_group().await.unwrap().expect("a snapshot group");
	let mut frames = Vec::new();
	while let Some(frame) = kio::wait(|waiter| group.poll_read_frame(waiter)).await.unwrap() {
		frames.push(frame.payload);
	}
	(group.start, frames)
}

/// Wrap a complete section in one PUSI TS packet on `pid` (pointer_field 0), padded to 188.
pub(crate) fn si_packet(pid: u16, section: &[u8]) -> Vec<u8> {
	si_packet_cc(pid, section, 0)
}

/// [`si_packet`] with an explicit continuity counter. A repetition must vary the
/// counter to reach the SI store at all: a byte-identical packet is dropped as a TS
/// duplicate before reassembly.
pub(crate) fn si_packet_cc(pid: u16, section: &[u8], cc: u8) -> Vec<u8> {
	let mut p = vec![
		0x47,
		0x40 | ((pid >> 8) as u8 & 0x1f),
		(pid & 0xff) as u8,
		0x10 | (cc & 0x0f),
		0x00,
	];
	p.extend_from_slice(section);
	assert!(p.len() <= 188, "section overflows one TS packet");
	p.resize(188, 0xff);
	p
}

/// Count the TS packets whose adaptation field sets `discontinuity_indicator`.
pub(crate) fn count_discontinuity(frames: &[Frame]) -> usize {
	frames
		.iter()
		.flat_map(|f| f.payload.as_chunks::<188>().0.iter())
		.filter(|p| p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x80 != 0)
		.count()
}

/// Import rig for SI-only fixtures: importer, catalog, and a consumer, all kept
/// alive so the SI tracks stay readable after `finish`.
pub(crate) struct SiRig {
	pub(crate) import: moq_mux::container::ts::Import<tscat::Ext>,
	pub(crate) catalog: moq_mux::catalog::Producer<tscat::Ext>,
	pub(crate) consumer: moq_net::broadcast::Consumer,
}

pub(crate) fn si_rig() -> SiRig {
	let mut rig = si_import();
	rig.import.decode_at(&BytesMut::from(&si_clock(1)[..]), None).unwrap();
	rig
}

/// A rig with no input decoded yet.
pub(crate) fn si_import() -> SiRig {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(
		&mut broadcast,
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let import = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
	SiRig {
		import,
		catalog,
		consumer,
	}
}

/// A program clock for SI-only input to be placed by: a PAT, a PMT for `program` with no
/// streams, and one PCR interval.
pub(crate) fn si_clock(program: u16) -> Vec<u8> {
	use super::ts_fixture::{Flags, MS, Mux};
	let mut mux = Mux::default();
	mux.pat(&[(program, 0x20)]).pmt(0x20, program, 0x1ff, &[], 0);
	mux.packet(0x1ff, Flags::pcr(0)).packet(0x1ff, Flags::pcr(40 * MS));
	mux.out
}

/// [`si_rig`] importing only `program`.
pub(crate) fn si_rig_selecting(program: u16) -> SiRig {
	let SiRig {
		import,
		catalog,
		consumer,
	} = si_import();
	let mut import = import.with_program(program);
	import.decode_at(&BytesMut::from(&si_clock(program)[..]), None).unwrap();
	SiRig {
		import,
		catalog,
		consumer,
	}
}

/// An SDT service loop entry for `service`, running, with a service_descriptor naming it.
pub(crate) fn sdt_service_entry(service: u16, name: &[u8]) -> Vec<u8> {
	let mut descriptor = vec![0x48, 0, 0x01, 1, b'P', name.len() as u8];
	descriptor.extend_from_slice(name);
	descriptor[1] = (descriptor.len() - 2) as u8;
	let mut entry = service.to_be_bytes().to_vec();
	entry.push(0xfd);
	entry.extend_from_slice(&[0x80, descriptor.len() as u8]);
	entry.extend_from_slice(&descriptor);
	entry
}

/// SDT actual section `number` of `last` for TSID 1 on ONID 2, listing `services`.
pub(crate) fn sdt_actual(version: u8, number: u8, last: u8, services: &[(u16, &[u8])]) -> Vec<u8> {
	let mut body = vec![0x00, 0x02, 0xff];
	for &(service, name) in services {
		body.extend(sdt_service_entry(service, name));
	}
	make_long_section(0x42, 1, version, number, last, &body)
}

/// EIT present/following actual section `number` of 1 for `service` on TSID 1, ONID 2.
pub(crate) fn eit_pf(service: u16, number: u8) -> Bytes {
	let body = [0x00, 0x01, 0x00, 0x02, 0x01, 0x4E, service as u8, number];
	Bytes::from(make_long_section(0x4E, service, 0, number, 1, &body))
}

pub(crate) fn nit() -> Bytes {
	Bytes::from(make_long_section(0x40, 1, 0, 0, 0, &[0xbb; 4]))
}

/// SI for services 1 and 2: an SDT listing service 1 in section 0 and service 2 in
/// section 1, EIT present/following for each, and a NIT.
pub(crate) fn two_service_si() -> Vec<u8> {
	let mut out = si_packet(0x0011, &sdt_actual(0, 0, 1, &[(1, b"One")]));
	out.extend(si_packet_cc(0x0011, &sdt_actual(0, 1, 1, &[(2, b"Two")]), 1));
	for (cc, section) in [eit_pf(1, 0), eit_pf(1, 1), eit_pf(2, 0), eit_pf(2, 1)]
		.iter()
		.enumerate()
	{
		out.extend(si_packet_cc(0x0012, section, cc as u8));
	}
	out.extend(si_packet(0x0010, &nit()));
	out
}

/// Build a well-formed short-form section (syntax indicator clear): header + body,
/// no extension, versioning, or CRC.
pub(crate) fn make_short_section(table_id: u8, body: &[u8]) -> Vec<u8> {
	let mut s = vec![
		table_id,
		0x30 | ((body.len() >> 8) as u8 & 0x0f),
		(body.len() & 0xff) as u8,
	];
	s.extend_from_slice(body);
	s
}

// Two exporters of one broadcast, started at different times, must render the same packets
// from the moment they overlap. That is what a redundant (SMPTE ST 2022-7) pair compares, and
// it is what lets a leg be restarted without the merge at the far end seeing the two disagree.
// See moq-dev/moq#2779.

/// 25 fps video.
pub(crate) const VIDEO_US: u64 = 40_000;

/// Video frames per group. Deliberately not a whole number of PSI intervals, so a table
/// cadence anchored anywhere but the media timeline drifts against the keyframes.
pub(crate) const GOP: u64 = 15;

/// Pull every frame an exporter can render without letting time pass.
pub(crate) fn poll_frames<S: moq_mux::catalog::Stream>(export: &mut Export<S>) -> Vec<Frame>
where
	S::Ext: tscat::Catalog,
{
	let waiter = kio::Waiter::noop();
	let mut out = Vec::new();
	while let std::task::Poll::Ready(frame) = export.poll_next(&waiter) {
		match frame.expect("exporter error") {
			Some(frame) => out.push(frame),
			None => break,
		}
	}
	out
}

/// Every PES unit, each PID in its own decode order, finishes arriving before it decodes, on
/// the clock a receiver recovers from the PCRs. Returns how many units were judged.
pub(crate) fn assert_on_time(frames: &[Frame]) -> usize {
	const WRAP: i128 = 1 << 33;
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	// PCRs unwrapped from the first, which a start a window before the timeline may wrap.
	let mut pcrs: Vec<(usize, f64, bool)> = Vec::new();
	for (at, base, _) in collect_pcrs(frames) {
		let discontinuity = ts[at * 188 + 5] & 0x80 != 0;
		let base = base as i128;
		let value = match pcrs.last() {
			Some(&(_, last, _)) => last + ((base - last as i128).rem_euclid(WRAP)) as f64,
			None => base as f64,
		};
		pcrs.push((at, value, discontinuity));
	}
	let first = pcrs.first().map_or(0.0, |&(_, value, _)| value);
	let time = |at: usize| {
		let k = pcrs.partition_point(|&(index, _, _)| index < at).checked_sub(1)?;
		let (&(a, ta, _), &(b, tb, discontinuity)) = (pcrs.get(k)?, pcrs.get(k + 1)?);
		// A flagged jump starts after the preceding slot's bytes finished. Spreading it
		// over those bytes would make media delivered on the old clock look late.
		let span = if discontinuity {
			PCR_INTERVAL.as_secs_f64() * 90_000.0
		} else {
			tb - ta
		};
		Some(ta + span * (at - a) as f64 / (b - a) as f64)
	};
	// Each PES: its PID, DTS (else PTS) on the PCRs' unwrapped scale, and its last packet.
	let mut units: Vec<(u16, f64, usize)> = Vec::new();
	for (at, packet) in ts.chunks(188).enumerate() {
		let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
		if pid == 0x1fff || packet[3] & 0x10 == 0 {
			continue;
		}
		let start = 4 + if packet[3] & 0x20 != 0 {
			usize::from(packet[4]) + 1
		} else {
			0
		};
		let pes = &packet[start.min(188)..];
		if packet[1] & 0x40 != 0 && pes.len() >= 14 && pes[..3] == [0, 0, 1] && pes[7] & 0x80 != 0 {
			let stamp = |b: &[u8]| {
				i128::from((b[0] >> 1) & 7) << 30
					| i128::from(b[1]) << 22
					| i128::from(b[2] >> 1) << 15
					| i128::from(b[3]) << 7
					| i128::from(b[4] >> 1)
			};
			let decode = if pes[7] & 0x40 != 0 {
				stamp(&pes[14..19])
			} else {
				stamp(&pes[9..14])
			};
			let decode = first + ((decode - first as i128).rem_euclid(WRAP)) as f64;
			units.push((pid, decode, at));
		} else if let Some(unit) = units.iter_mut().rev().find(|unit| unit.0 == pid) {
			unit.2 = at;
		}
	}
	let mut last: std::collections::HashMap<u16, f64> = std::collections::HashMap::new();
	let mut judged = 0;
	for &(pid, decode, end) in &units {
		if let Some(previous) = last.insert(pid, decode) {
			assert!(
				decode >= previous,
				"PID {pid} decodes at {decode} after a unit at {previous}"
			);
		}
		let Some(arrived) = time(end + 1) else { continue };
		assert!(
			arrived <= decode,
			"PID {pid}: the unit decoding at {decode} finishes arriving at {arrived:.1}"
		);
		judged += 1;
	}
	judged
}

/// I P B B ... in decode order, a GOP of 15, each presented a frame after it arrives.
pub(crate) const UNTIMED_ORDER: [u64; 15] = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 12, 10, 11, 14, 13];

/// An untimed High picture of `tick`, in decode order, a minute in at `offset`.
pub(crate) fn untimed_frame(offset: u64, tick: u64) -> Frame {
	let (gop, index) = (tick / GOP, tick % GOP);
	let keyframe = index == 0;
	let slice = if keyframe {
		vec![0x65u8; 3_000]
	} else {
		vec![0x41u8; 400]
	};
	{
		let mut value = Frame::new(
			Timestamp::from_micros(offset + (gop * GOP + UNTIMED_ORDER[index as usize] + 1) * VIDEO_US).unwrap(),
			length_prefixed(&[&slice]),
		);
		value.keyframe = keyframe;
		value
	}
}

/// A live broadcast of the untimed 720p High video alone, exported behind `delay`: the export,
/// the video's producer, and what keeps the broadcast open.
pub(crate) async fn untimed_live(
	delay: Duration,
) -> (Export<moq_mux::catalog::Consumer>, Producer<HangWire>, impl Sized) {
	let origin = super::produce_origin();
	let route = moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (live, mut catalog) = publish_live::<()>(&origin, route);
	let video = h264_rendition(&mut live.broadcast().clone(), &mut catalog, "high.avc1");
	{
		let mut snapshot = catalog.modify(None).unwrap();
		let config = snapshot.video.renditions.get_mut("high.avc1").unwrap();
		config.codec = H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		}
		.into();
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
	}
	let export = open_export(super::resolved(&origin, "live").await, delay)
		.await
		.unwrap();
	(export, video, (origin, live, catalog))
}

/// Read the export into `bytes` until they carry `count` video PES, for at most `limit`: their
/// PTS and DTS, or `None` if the limit passed first.
pub(crate) async fn until_pictures(
	export: &mut Export<moq_mux::catalog::Consumer>,
	bytes: &mut Vec<u8>,
	count: usize,
	limit: Duration,
) -> Option<Vec<(u64, u64)>> {
	let read = async {
		loop {
			let pictures = video_pes_timing(bytes);
			if pictures.len() >= count {
				return pictures;
			}
			let frame = export.next().await.unwrap().expect("the export continues");
			bytes.extend_from_slice(&frame.payload);
		}
	};
	kio::clock::timeout(limit, read).await.ok()
}

pub(crate) fn collect_pcrs(frames: &[Frame]) -> Vec<(usize, u64, u128)> {
	let mut at = 0;
	let mut pcrs = Vec::new();
	for frame in frames {
		for packet in frame.payload.chunks(188) {
			// A clock packet, or the clock PID's packet that carries the slot's PCR.
			if packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0 {
				let base = (u64::from(packet[6]) << 25)
					| (u64::from(packet[7]) << 17)
					| (u64::from(packet[8]) << 9)
					| (u64::from(packet[9]) << 1)
					| u64::from(packet[10] >> 7);
				pcrs.push((at, base, frame.timestamp.as_micros().unwrap()));
			}
			at += 1;
		}
	}
	pcrs
}

pub(crate) struct Clocked {
	pub(crate) packets: usize,
	pub(crate) ticks: u64,
	pub(crate) nulls: usize,
	pub(crate) max_gap: u64,
}

impl Clocked {
	pub(crate) fn of(ts: &[u8]) -> Self {
		const WRAP: u64 = (1 << 33) * 300;
		let mut first = None;
		let mut last = None;
		let mut nulls = 0;
		let mut max_gap = 0;
		let mut span = 0;
		for (index, packet) in ts.chunks(188).enumerate() {
			let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
			if pid == 0x1fff {
				nulls += 1;
			}
			if packet[3] & 0x20 != 0 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
				let base = (u64::from(packet[6]) << 25)
					| (u64::from(packet[7]) << 17)
					| (u64::from(packet[8]) << 9)
					| (u64::from(packet[9]) << 1)
					| (u64::from(packet[10]) >> 7);
				let ticks = base * 300 + ((u64::from(packet[10] & 1) << 8) | u64::from(packet[11]));
				// The exporter backs the clock off through the 33-bit wrap at the start.
				if let Some(prev) = last.replace((index, ticks)) {
					let gap = (ticks + WRAP - prev.1) % WRAP;
					max_gap = max_gap.max(gap);
					span += gap;
				}
				first.get_or_insert(index);
			}
		}
		let (first, last) = (first.expect("no PCR"), last.expect("no PCR"));
		Self {
			packets: last.0 - first,
			ticks: span,
			nulls,
			max_gap,
		}
	}

	/// The multiplex rate in bits per second.
	pub(crate) fn rate(&self) -> u64 {
		(self.packets as u128 * 188 * 8 * 27_000_000 / u128::from(self.ticks)) as u64
	}
}

/// A TS source arriving on its own clock, written to an import 100 ms of data a step, and an export
/// that joins once the import has read its first `head` bytes.
pub(crate) struct Joined {
	pub(crate) data: &'static [u8],
	pub(crate) read: usize,
	pub(crate) import: moq_mux::container::ts::Import<tscat::Ext>,
	pub(crate) catalog: moq_mux::catalog::Producer<tscat::Ext>,
	pub(crate) export: Export<moq_mux::catalog::Consumer<tscat::Ext>>,
	pub(crate) _broadcast: moq_net::broadcast::Consumer,
	pub(crate) started: kio::clock::Instant,
	/// What the export wrote, and when its first output came.
	pub(crate) out: BytesMut,
	pub(crate) first: Option<Duration>,
}

/// How much the source and the clock advance in a step.
pub(crate) const STEP: Duration = Duration::from_millis(100);

impl Joined {
	pub(crate) async fn new(data: &'static [u8], head: usize) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
		import.decode_at(&data[..head], None).unwrap();
		let source = super::announced(&consumer).await;
		let stream = source
			.catalog::<tscat::Ext>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		Self {
			data,
			read: head,
			import,
			catalog,
			export: Export::new(source, stream)
				.with_delay(moq_mux::container::export::Delay::Fixed(Duration::from_millis(500)))
				.unwrap(),
			_broadcast: consumer,
			started: kio::clock::now(),
			out: BytesMut::new(),
			first: None,
		}
	}

	/// Run for `steps`, the source writing a step's worth of its data each.
	pub(crate) async fn run(&mut self, steps: usize) {
		// The bytes a step of the source carries, in whole packets.
		let chunk = (Clocked::of(self.data).rate() / 8 * STEP.as_millis() as u64 / 1000) as usize / 188 * 188;
		for _ in 0..steps {
			let end = (self.read + chunk).min(self.data.len());
			self.import.decode_at(&self.data[self.read..end], None).unwrap();
			self.read = end;
			let until = kio::clock::now().saturating_add(STEP);
			while let Ok(frame) = kio::clock::timeout_at(until, self.export.next()).await {
				let Some(frame) = frame.expect("exporter error") else {
					break;
				};
				self.first.get_or_insert(self.started.elapsed());
				self.out.extend_from_slice(&frame.payload);
			}
		}
	}
}

/// Whether 33-bit 90 kHz time `a` is past `b`, across a wrap: a clock that starts before zero
/// wraps there.
pub(crate) fn after(a: u64, b: u64) -> bool {
	const WRAP: u64 = 1 << 33;
	let ahead = a.wrapping_sub(b) % WRAP;
	ahead != 0 && ahead < WRAP / 2
}

/// A live publisher of H.264 whose HRD declares a 1 s buffer delay, beside AAC.
pub(crate) struct HrdLeg {
	pub(crate) _route: moq_net::origin::Route,
	pub(crate) catalog: moq_mux::catalog::Producer<tscat::Ext>,
	pub(crate) video: Producer<HangWire>,
	pub(crate) audio: Producer<HangWire>,
}

impl HrdLeg {
	pub(crate) fn new(
		origin: &moq_net::origin::Producer,
		route: moq_net::origin::RouteOptions,
		mux_rate: Option<u64>,
	) -> Self {
		use super::h264::{PPS, SPS_HRD};

		let (route, mut catalog) = publish_live::<tscat::Ext>(origin, route);
		catalog.modify(None).unwrap().ext.mpegts.mux_rate = mux_rate;
		let mut broadcast = route.broadcast().clone();
		let video = h264_rendition(&mut broadcast, &mut catalog, "v.avc1");
		for config in catalog.modify(None).unwrap().video.renditions.values_mut() {
			config.description =
				Some(super::build_avcc(&[Bytes::from_static(SPS_HRD)], &[Bytes::from_static(PPS)]).unwrap());
		}
		let audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
		Self {
			_route: route,
			catalog,
			video,
			audio,
		}
	}

	/// Write what is due `ms` in, called every 20 ms: 25 pictures a second, a keyframe in each.
	pub(crate) fn write(&mut self, ms: u64) {
		if ms.is_multiple_of(40) {
			let keyframe = ms.is_multiple_of(1_000);
			self.video
				.write({
					let mut value = Frame::new(
						Timestamp::from_millis(60_000 + ms).unwrap(),
						Bytes::from_static(if keyframe {
							&[0, 0, 0, 2, 0x65, 0x88]
						} else {
							&[0, 0, 0, 2, 0x41, 0x9a]
						}),
					);
					value.keyframe = keyframe;
					value
				})
				.unwrap();
		}
		write_aac(&mut self.audio, ms);
	}
}

/// Publish a Legacy AAC rendition named `name`.
pub(crate) fn aac_rendition<E: moq_mux::catalog::hang::CatalogExt>(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut moq_mux::catalog::Producer<E>,
	name: &str,
) -> Producer<HangWire> {
	let track = broadcast
		.create_track(name, hang::container::track_info(::hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
	cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
	cfg.container = Container::Legacy;
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(name.to_string(), cfg);
	Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data))
}

/// Write one AAC frame at `ms`, in a group of its own.
pub(crate) fn write_aac(producer: &mut Producer<HangWire>, ms: u64) {
	producer
		.write({
			let mut value = Frame::new(
				Timestamp::from_millis(60_000 + ms).unwrap(),
				Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
			);
			value.keyframe = true;
			value
		})
		.unwrap();
	producer.cut(None).unwrap();
}

/// Publish an empty catalog at `live` under `route`.
pub(crate) fn publish_live<E: moq_mux::catalog::hang::CatalogExt>(
	origin: &moq_net::origin::Producer,
	route: moq_net::origin::RouteOptions,
) -> (moq_net::origin::Route, moq_mux::catalog::Producer<E>) {
	let broadcast = origin.route("live", route).unwrap();
	let config = moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<E>::default());
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), config).unwrap();
	(broadcast, catalog)
}

/// Publish a Legacy H.264 rendition named `name`, described out of band.
pub(crate) fn h264_rendition<E: moq_mux::catalog::hang::CatalogExt>(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &mut moq_mux::catalog::Producer<E>,
	name: &str,
) -> Producer<HangWire> {
	let track = broadcast
		.create_track(name, hang::container::track_info(::hang::catalog::PRIORITY.video))
		.unwrap();
	let mut cfg = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	cfg.container = Container::Legacy;
	cfg.description = Some(super::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(name.to_string(), cfg);
	Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data))
}

/// The PIDs whose first packet in `frames` does not flag a discontinuity.
pub(crate) fn unflagged(frames: &[Frame]) -> Vec<u16> {
	let mut seen = std::collections::HashSet::new();
	let mut out = Vec::new();
	for packet in frames.iter().flat_map(|f| f.payload.as_chunks::<188>().0.iter()) {
		let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		if pid == 0x1fff || !seen.insert(pid) {
			continue;
		}
		if !(packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0) {
			out.push(pid);
		}
	}
	out
}

/// Publish a catalog-only broadcast at `live`, for a test of what follows its end.
pub(crate) fn publish_bare(
	origin: &moq_net::origin::Producer,
	identity: Option<&moq_net::Identity>,
) -> (moq_net::origin::Route, moq_mux::catalog::Producer<()>) {
	let route = moq_net::origin::RouteOptions::default();
	publish_live::<()>(
		origin,
		identity.map_or(route.clone(), |identity| route.with_identity(identity.clone(), 0)),
	)
}

/// Follow the broadcast at `live` with a fresh export of it.
pub(crate) async fn follower(origin: &moq_net::origin::Producer) -> moq_mux::container::ts::Follower {
	let source = super::resolved(origin, "live").await;
	moq_mux::container::ts::Follower::new(open_export(source, std::time::Duration::ZERO).await.unwrap()).unwrap()
}

/// Whether `follower` yields nothing for `within`.
pub(crate) async fn waits(follower: &mut moq_mux::container::ts::Follower, within: Duration) -> bool {
	kio::clock::timeout(within, follower.next()).await.is_err()
}

/// End a catalog-only broadcast cleanly.
pub(crate) fn finish((broadcast, mut catalog): (moq_net::origin::Route, moq_mux::catalog::Producer<()>)) {
	catalog.finish().unwrap();
	drop((broadcast, catalog));
}

/// Announce `identity` at `live`, refusing every track request with `NotFound` until the
/// returned task is aborted, which ends the broadcast.
pub(crate) fn publish_refusing(
	origin: &moq_net::origin::Producer,
	identity: &moq_net::Identity,
) -> tokio::task::JoinHandle<()> {
	let broadcast = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0),
		)
		.unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	tokio::spawn(async move {
		let _broadcast = broadcast;
		while let Ok(request) = dynamic.requested_track().await {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		}
	})
}

/// Announce a new identity at `live` that never answers a track request while both are held.
pub(crate) fn publish_silent(
	origin: &moq_net::origin::Producer,
) -> (moq_net::origin::Route, moq_net::broadcast::Requests) {
	publish_silent_at(origin, 0)
}

/// [`publish_silent`] at a cost of its own.
pub(crate) fn publish_silent_at(
	origin: &moq_net::origin::Producer,
	cost: u64,
) -> (moq_net::origin::Route, moq_net::broadcast::Requests) {
	let route = moq_net::origin::RouteOptions::default()
		.with_identity(moq_net::Identity::random(), 0)
		.with_cost(cost);
	let route = origin.route("live", route).unwrap();
	let unanswered = route.broadcast().requests();
	(route, unanswered)
}

/// The PTS of `groups` that are not `dropped`, sorted.
pub(crate) fn kept(groups: &[u64], dropped: &[u64]) -> Vec<u64> {
	let mut kept: Vec<u64> = groups.iter().copied().filter(|pts| !dropped.contains(pts)).collect();
	kept.sort_unstable();
	kept
}

/// The audio PTS in `frames`.
pub(crate) fn audio_pts(frames: &[Frame]) -> Vec<u64> {
	let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	collect_pes_pts(&bytes).1
}

/// The packets of `data` up to and including each PCR on `pid`, with the PCR in 27 MHz ticks.
pub(crate) fn pcr_chunks(data: &[u8], pid: u16) -> Vec<(usize, u64)> {
	data.chunks(188)
		.enumerate()
		.filter(|(_, packet)| (u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2])) == pid)
		.filter(|(_, packet)| packet[3] & 0x20 != 0 && packet[4] >= 7 && packet[5] & 0x10 != 0)
		.map(|(index, packet)| {
			let base = packet[6..10].iter().fold(0, |base, &byte| base << 8 | u64::from(byte)) << 1
				| u64::from(packet[10] >> 7);
			(
				index + 1,
				base * 300 + (u64::from(packet[10] & 1) << 8 | u64::from(packet[11])),
			)
		})
		.collect()
}
