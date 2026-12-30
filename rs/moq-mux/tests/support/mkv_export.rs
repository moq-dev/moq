//! Helpers shared by the `mkv_export` tests here and the private ones in `src/container/mkv/export_test.rs`.

use super::media::{LateVideo, Live, PPS};
use bytes::Bytes;
use moq_mux::container::mkv::Export;
use std::io::Cursor;
use std::time::Duration;
use webm_iterable::WebmIterator;
use webm_iterable::matroska_spec::{Master, MatroskaSpec, SimpleBlock};

/// A drift budget no test timeline comes close to, so the exporter reads every group.
///
/// The media track's full max age, so an exporter started after publishing
/// can still read every fresh group. These tests import a whole file and only then
/// export it, which the exporter's default
/// [`std::time::Duration::ZERO`](std::time::Duration::ZERO) collapses to the live edge:
/// completeness has to be asked for, exactly as a real recorder does.
pub(crate) const RECORDING_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// An AVC rendition that declares a reorder depth of two.
pub(crate) fn declared_avc() -> Live {
	pyramid_avc(Some(2))
}

/// An AVC rendition whose SPS declares a reorder depth of two at 25 fps, with the catalog
/// `reorder` given.
pub(crate) fn pyramid_avc(reorder: Option<u8>) -> Live {
	Live::new(".avc1", move |catalog, name| {
		let mut config = ::hang::catalog::VideoConfig::new(::hang::catalog::H264 {
			profile: 100,
			constraints: 0,
			level: 10,
			in_band: false,
		});
		config.coded_width = Some(64);
		config.coded_height = Some(64);
		config.reorder = reorder;
		config.container = ::hang::catalog::Container::Legacy;
		config.description = Some(
			super::build_avcc(
				&[Bytes::from_static(super::h264::SPS_PYRAMID)],
				&[Bytes::from_static(PPS)],
			)
			.unwrap(),
		);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	})
}

/// The next chunk, required to be ready without another frame arriving.
pub(crate) async fn chunk_now(exporter: &mut moq_mux::container::mkv::Export<moq_mux::catalog::Consumer>) -> Bytes {
	kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next())
		.await
		.expect("waited for a successor frame")
		.expect("exporter failed")
		.expect("expected a chunk")
}

/// Every chunk the exporter can produce without waiting for more input, or its error.
pub(crate) async fn drain_now(
	exporter: &mut moq_mux::container::mkv::Export<moq_mux::catalog::Consumer>,
) -> moq_mux::Result<Vec<u8>> {
	let mut out = Vec::new();
	while let Ok(next) = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next()).await {
		match next? {
			Some(chunk) => out.extend_from_slice(&chunk),
			None => break,
		}
	}
	Ok(out)
}

/// Add a Legacy AAC rendition to `live`.
pub(crate) fn add_aac(live: &mut Live) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
	live.add_track(".aac", |catalog, name| {
		let mut config = ::hang::catalog::AudioConfig::new(::hang::catalog::AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		config.container = ::hang::catalog::Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	})
}

/// The `(track number, payload)` of every block in `mkv`.
pub(crate) fn blocks(mkv: Vec<u8>) -> Vec<(u64, Vec<u8>)> {
	WebmIterator::new(&mut Cursor::new(mkv), &[])
		.filter_map(|tag| match tag {
			Ok(MatroskaSpec::SimpleBlock(data)) => {
				let block = SimpleBlock::try_from(&data).unwrap();
				Some((block.track, block.read_frame_data().unwrap()[0].data.to_vec()))
			}
			_ => None,
		})
		.collect()
}

/// The fields of every TrackEntry in `mkv`.
pub(crate) fn track_entries(mkv: &[u8]) -> Vec<Vec<MatroskaSpec>> {
	WebmIterator::new(&mut Cursor::new(mkv), &[MatroskaSpec::Tracks(Master::Start)])
		.filter_map(|tag| match tag.unwrap() {
			MatroskaSpec::Tracks(Master::Full(entries)) => Some(entries),
			_ => None,
		})
		.flatten()
		.map(|entry| match entry {
			MatroskaSpec::TrackEntry(Master::Full(fields)) => fields,
			other => panic!("expected a TrackEntry, got {other:?}"),
		})
		.collect()
}

/// The catalog an import of `mkv` publishes.
pub(crate) fn reimport(mkv: &[u8]) -> moq_mux::catalog::hang::Catalog {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut import = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	import.decode(mkv).unwrap();
	catalog.snapshot()
}

/// Every media frame in `out` so far, as whether it is video and its time in ms.
pub(crate) fn media_times(out: &[u8]) -> Vec<(bool, u64)> {
	let mut start = 0;
	let mut times = Vec::new();
	for tag in WebmIterator::new(&mut Cursor::new(out), &[]) {
		match tag.unwrap() {
			MatroskaSpec::Timestamp(at) => start = at,
			MatroskaSpec::SimpleBlock(data) => {
				let block = SimpleBlock::try_from(&data).unwrap();
				let video = block.read_frame_data().unwrap()[0].data != LateVideo::AUDIO;
				times.push((video, start.checked_add_signed(block.timestamp.into()).unwrap()));
			}
			_ => {}
		}
	}
	times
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
