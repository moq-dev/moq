//! Helpers shared by the `mkv_import` tests here and the private ones in `src/container/mkv/import_test.rs`.

use std::io::Cursor;
use webm_iterable::WebmWriter;
use webm_iterable::matroska_spec::{Master, MatroskaSpec, SimpleBlock};

/// Build a minimal WebM byte stream with the given tracks and blocks.
pub(crate) struct MkvBuilder {
	pub(crate) tags: Vec<MatroskaSpec>,
}

impl MkvBuilder {
	pub(crate) fn new() -> Self {
		Self { tags: Vec::new() }
	}

	pub(crate) fn header(mut self, doc_type: &str) -> Self {
		self.tags.push(MatroskaSpec::Ebml(Master::Full(vec![
			MatroskaSpec::DocType(doc_type.to_string()),
			MatroskaSpec::DocTypeVersion(2),
			MatroskaSpec::DocTypeReadVersion(2),
		])));
		self
	}

	pub(crate) fn segment_start(mut self) -> Self {
		self.tags.push(MatroskaSpec::Segment(Master::Start));
		self
	}

	pub(crate) fn segment_end(mut self) -> Self {
		self.tags.push(MatroskaSpec::Segment(Master::End));
		self
	}

	pub(crate) fn info(mut self, timestamp_scale_ns: u64) -> Self {
		self.tags
			.push(MatroskaSpec::Info(Master::Full(vec![MatroskaSpec::TimestampScale(
				timestamp_scale_ns,
			)])));
		self
	}

	pub(crate) fn track_video(mut self, number: u64, codec_id: &str, width: u64, height: u64) -> Self {
		self.tags
			.push(MatroskaSpec::Tracks(Master::Full(vec![MatroskaSpec::TrackEntry(
				Master::Full(vec![
					MatroskaSpec::TrackNumber(number),
					MatroskaSpec::TrackUID(number),
					MatroskaSpec::TrackType(1),
					MatroskaSpec::CodecID(codec_id.to_string()),
					MatroskaSpec::Video(Master::Full(vec![
						MatroskaSpec::PixelWidth(width),
						MatroskaSpec::PixelHeight(height),
					])),
				]),
			)])));
		self
	}

	pub(crate) fn tracks(mut self, entries: Vec<MatroskaSpec>) -> Self {
		self.tags.push(MatroskaSpec::Tracks(Master::Full(entries)));
		self
	}

	pub(crate) fn cluster<F>(mut self, cluster_timestamp: u64, blocks: F) -> Self
	where
		F: FnOnce() -> Vec<MatroskaSpec>,
	{
		self.tags.push(MatroskaSpec::Cluster(Master::Start));
		self.tags.push(MatroskaSpec::Timestamp(cluster_timestamp));
		self.tags.extend(blocks());
		self.tags.push(MatroskaSpec::Cluster(Master::End));
		self
	}

	pub(crate) fn build(self) -> Vec<u8> {
		let mut dest = Cursor::new(Vec::new());
		{
			let mut writer = WebmWriter::new(&mut dest);
			for tag in &self.tags {
				writer.write(tag).expect("write tag");
			}
		}
		dest.into_inner()
	}
}

pub(crate) fn simple_block(track: u64, rel_ts: i16, keyframe: bool, payload: &[u8]) -> MatroskaSpec {
	let sb = SimpleBlock::new_uncheked(payload, track, rel_ts, false, None, false, keyframe);
	sb.into()
}

pub(crate) fn track_entry_audio_opus(number: u64, sample_rate: f64, channels: u64) -> MatroskaSpec {
	// Minimal OpusHead: magic + version + channels + pre-skip + sample_rate (LE) + gain + mapping.
	let mut head = Vec::new();
	head.extend_from_slice(b"OpusHead");
	head.push(1); // version
	head.push(channels as u8);
	head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
	head.extend_from_slice(&(sample_rate as u32).to_le_bytes());
	head.extend_from_slice(&0i16.to_le_bytes()); // gain
	head.push(0); // mapping family

	MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(number),
		MatroskaSpec::TrackUID(number),
		MatroskaSpec::TrackType(2),
		MatroskaSpec::CodecID("A_OPUS".to_string()),
		MatroskaSpec::CodecPrivate(head),
		MatroskaSpec::Audio(Master::Full(vec![
			MatroskaSpec::SamplingFrequency(sample_rate),
			MatroskaSpec::Channels(channels),
		])),
	]))
}

pub(crate) fn track_entry_video_vp9(number: u64, width: u64, height: u64) -> MatroskaSpec {
	MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(number),
		MatroskaSpec::TrackUID(number),
		MatroskaSpec::TrackType(1),
		MatroskaSpec::CodecID("V_VP9".to_string()),
		MatroskaSpec::Video(Master::Full(vec![
			MatroskaSpec::PixelWidth(width),
			MatroskaSpec::PixelHeight(height),
		])),
	]))
}

pub(crate) fn run(data: &[u8]) -> moq_mux::catalog::hang::Catalog {
	try_run(data).expect("decode")
}

pub(crate) fn try_run(data: &[u8]) -> moq_mux::Result<moq_mux::catalog::hang::Catalog> {
	let _clock = super::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut mkv = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	let buf = bytes::BytesMut::from(data);
	mkv.decode(&buf)?;
	let _finished = mkv.finish().expect("finish");
	Ok(catalog.snapshot())
}

// A supported malformed track must fail the import, even beside a usable track.
pub(crate) fn assert_out_of_range(track: MatroskaSpec, field: &str) {
	let _clock = super::mock();
	for reverse in [false, true] {
		let mut tracks = vec![track_entry_audio_opus(1, 48_000.0, 2), track.clone()];
		if reverse {
			tracks.reverse();
		}
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(tracks)
			.segment_end()
			.build();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
		let result = import.decode(&data).and_then(|()| import.finish().map(drop));
		assert!(
			matches!(&result, Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::ValueOutOfRange(name))) if *name == field),
			"{field}, reverse {reverse}: {result:?}"
		);
	}
}

pub(crate) fn aspect_file(codec_id: &str, private: Option<Vec<u8>>, extra: Vec<MatroskaSpec>) -> Vec<u8> {
	let mut video = vec![MatroskaSpec::PixelWidth(1440), MatroskaSpec::PixelHeight(1080)];
	video.extend(extra);
	let mut track = vec![
		MatroskaSpec::TrackNumber(1),
		MatroskaSpec::TrackUID(1),
		MatroskaSpec::TrackType(1),
		MatroskaSpec::CodecID(codec_id.into()),
		MatroskaSpec::Video(Master::Full(video)),
	];
	if let Some(private) = private {
		track.push(MatroskaSpec::CodecPrivate(private));
	}
	MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![MatroskaSpec::TrackEntry(Master::Full(track))])
		.segment_end()
		.build()
}

/// A BlockGroup holding `children` around a Block for `track` with `payload`.
pub(crate) fn block_group(
	track: u64,
	timestamp: i16,
	payload: &[u8],
	before: Vec<MatroskaSpec>,
	after: Vec<MatroskaSpec>,
) -> MatroskaSpec {
	let MatroskaSpec::SimpleBlock(raw) = simple_block(track, timestamp, false, payload) else {
		unreachable!()
	};
	let mut children = before;
	children.push(MatroskaSpec::Block(raw));
	children.extend(after);
	MatroskaSpec::BlockGroup(Master::Full(children))
}

/// A VP9 file whose one cluster holds `blocks`.
pub(crate) fn vp9_file(blocks: Vec<MatroskaSpec>) -> Vec<u8> {
	MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 16, 16)
		.cluster(0, || blocks)
		.segment_end()
		.build()
}
