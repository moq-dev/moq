//! Helpers shared by the `flv_export` tests here and the private ones in `src/container/flv/export_test.rs`.

use super::media::LateVideo;
use bytes::Bytes;
use moq_mux::container::flv::Export;
use std::time::Duration;

/// A millisecond media track: the frames written here carry timestamps. It declares media's
/// max age, so an exporter started after publishing still reads the superseded groups.
pub(crate) fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(hang::container::MAX_AGE)
}

/// Open an FLV export on the hang catalog of `source`.
pub(crate) async fn open_export(source: moq_mux::Source) -> Export<moq_mux::catalog::Consumer> {
	let catalog = source
		.catalog::<()>(moq_mux::catalog::CatalogFormat::default())
		.await
		.expect("catalog");
	Export::new(source, catalog)
}

/// A minimal `AVCDecoderConfigurationRecord` (profile 0x42, level 0x1f, one SPS + PPS).
pub(crate) fn avcc() -> Vec<u8> {
	let sps = [0x67u8, 0x42, 0xc0, 0x1f];
	let mut out = vec![0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, sps.len() as u8];
	out.extend_from_slice(&sps);
	out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
	out
}

/// An avcC carrying `sps`.
pub(crate) fn sps_avcc(sps: &'static [u8]) -> Bytes {
	let pps = Bytes::from_static(super::h264::PPS);
	super::build_avcc(&[Bytes::from_static(sps)], &[pps]).unwrap()
}

/// AudioSpecificConfig for AAC-LC, 44100 Hz, stereo.
pub(crate) const ASC: [u8; 2] = [0x12, 0x10];

/// A minimal avcC like [`avcc`], but with a caller-chosen level byte so two video
/// renditions carry distinct codec configs.
pub(crate) fn avcc_level(level: u8) -> Vec<u8> {
	let sps = [0x67u8, 0x42, 0xc0, level];
	let mut out = vec![0x01, 0x42, 0xc0, level, 0xff, 0xe1, 0x00, sps.len() as u8];
	out.extend_from_slice(&sps);
	out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
	out
}

pub(crate) struct ParsedTag {
	pub(crate) tag_type: u8,
	pub(crate) timestamp: u32,
	pub(crate) body: Vec<u8>,
}

/// Parse an FLV byte stream into its tags (skipping the 9-byte file header and
/// every `PreviousTagSize`).
pub(crate) fn parse_tags(flv: &[u8]) -> Vec<ParsedTag> {
	let mut tags = Vec::new();
	let mut off = 9 + 4; // file header + PreviousTagSize0
	while off + 11 <= flv.len() {
		let tag_type = flv[off];
		let size = super::flv::read_u24(&flv[off + 1..off + 4]) as usize;
		let timestamp = super::flv::read_u24(&flv[off + 4..off + 7]) | ((flv[off + 7] as u32) << 24);
		let body_start = off + 11;
		if body_start + size + 4 > flv.len() {
			break;
		}
		tags.push(ParsedTag {
			tag_type,
			timestamp,
			body: flv[body_start..body_start + size].to_vec(),
		});
		off = body_start + size + 4;
	}
	tags
}

/// Every media frame in `out` so far, as whether it is video and its time in ms.
pub(crate) fn media_times(out: &[u8]) -> Vec<(bool, u64)> {
	if out.is_empty() {
		return Vec::new();
	}
	(parse_tags(out).iter())
		// Leaving out the sequence headers.
		.filter(|tag| tag.body[1] != 0)
		.map(|tag| (tag.tag_type == super::flv::TAG_VIDEO, tag.timestamp.into()))
		.collect()
}

pub(crate) type Exporter = Export<moq_mux::catalog::Consumer>;

/// What `export` writes of a [`LateVideo`] while `steps` of its video groups are let through, one
/// step a second.
pub(crate) async fn late_video(export: &mut Exporter, late: &LateVideo, steps: &[usize]) -> Vec<Vec<(bool, u64)>> {
	let mut out = drain_ready(export).await;
	let mut seen = vec![media_times(&out)];
	for step in steps {
		late.link.admit(*step);
		out.extend(drain_ready(export).await);
		seen.push(media_times(&out));
	}
	seen
}

/// Everything `export` writes within a second.
pub(crate) async fn drain_ready(export: &mut Exporter) -> Vec<u8> {
	let mut out = Vec::new();
	let end = kio::clock::now().saturating_add(Duration::from_secs(1));
	while let Ok(next) = kio::clock::timeout(end.saturating_duration_since(kio::clock::now()), export.next()).await {
		match next.unwrap() {
			Some(chunk) => out.extend_from_slice(&chunk),
			None => break,
		}
	}
	out
}

pub(crate) fn from_start() -> moq_mux::container::export::Delay {
	moq_mux::container::export::Delay::Unbounded
}
