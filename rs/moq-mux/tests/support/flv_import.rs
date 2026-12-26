//! Helpers shared by the `flv_import` tests here and the private ones in `src/container/flv/import_test.rs`.

use moq_mux::container::flv::Import;

/// A minimal `AVCDecoderConfigurationRecord`: AVC-LC baseline (profile 0x42,
/// level 0x1f) with one SPS and one PPS.
pub(crate) fn avcc() -> Vec<u8> {
	let sps = [0x67u8, 0x42, 0xc0, 0x1f];
	let mut out = vec![0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, sps.len() as u8];
	out.extend_from_slice(&sps);
	out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]); // numPPS, PPS len, PPS
	out
}

/// AudioSpecificConfig for AAC-LC, 44100 Hz, stereo.
pub(crate) const ASC: [u8; 2] = [0x12, 0x10];

pub(crate) fn flv_header(flags: u8) -> Vec<u8> {
	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(flags);
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());
	out
}

/// Append an FLV tag (header + body + trailing PreviousTagSize) to `out`.
pub(crate) fn write_tag(out: &mut Vec<u8>, tag_type: u8, timestamp: u32, body: &[u8]) {
	out.push(tag_type);
	out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]); // 24-bit data size
	out.extend_from_slice(&timestamp.to_be_bytes()[1..]); // 24-bit timestamp (low)
	out.push((timestamp >> 24) as u8); // timestamp extension
	out.extend_from_slice(&[0, 0, 0]); // stream id
	out.extend_from_slice(body);
	out.extend_from_slice(&(11 + body.len() as u32).to_be_bytes());
}

/// Build a tiny FLV: header, AVC + AAC sequence headers, one keyframe, one audio frame.
pub(crate) fn synth_flv() -> Vec<u8> {
	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1); // version
	out.push(0x05); // flags: audio | video
	out.extend_from_slice(&9u32.to_be_bytes()); // data offset
	out.extend_from_slice(&0u32.to_be_bytes()); // PreviousTagSize0

	// AVC sequence header.
	let mut vseq = vec![
		(super::flv::FRAME_TYPE_KEY << 4) | super::flv::VIDEO_CODEC_AVC,
		super::flv::AVC_SEQUENCE_HEADER,
		0,
		0,
		0,
	];
	vseq.extend_from_slice(&avcc());
	write_tag(&mut out, super::flv::TAG_VIDEO, 0, &vseq);

	// AAC sequence header.
	let mut aseq = vec![super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_SEQUENCE_HEADER];
	aseq.extend_from_slice(&ASC);
	write_tag(&mut out, super::flv::TAG_AUDIO, 0, &aseq);

	// One keyframe NALU (length-prefixed IDR).
	let nalu = [0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let mut vframe = vec![
		(super::flv::FRAME_TYPE_KEY << 4) | super::flv::VIDEO_CODEC_AVC,
		super::flv::AVC_NALU,
		0,
		0,
		0,
	];
	vframe.extend_from_slice(&nalu);
	write_tag(&mut out, super::flv::TAG_VIDEO, 0, &vframe);

	// One raw AAC frame.
	let mut aframe = vec![super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_RAW];
	aframe.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
	write_tag(&mut out, super::flv::TAG_AUDIO, 0, &aframe);

	out
}

/// FLV video tags: an AVC sequence header carrying `avcc()`, then one keyframe of `nalus`.
pub(crate) fn avc_session(nalus: &[u8]) -> (Vec<u8>, Vec<u8>) {
	let mut headers = flv_header(0x05);
	let mut vseq = vec![
		(super::flv::FRAME_TYPE_KEY << 4) | super::flv::VIDEO_CODEC_AVC,
		super::flv::AVC_SEQUENCE_HEADER,
		0,
		0,
		0,
	];
	vseq.extend_from_slice(&avcc());
	write_tag(&mut headers, super::flv::TAG_VIDEO, 0, &vseq);
	let mut aseq = vec![super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_SEQUENCE_HEADER];
	aseq.extend_from_slice(&ASC);
	write_tag(&mut headers, super::flv::TAG_AUDIO, 0, &aseq);

	let mut keyframe = Vec::new();
	let mut vframe = vec![
		(super::flv::FRAME_TYPE_KEY << 4) | super::flv::VIDEO_CODEC_AVC,
		super::flv::AVC_NALU,
		0,
		0,
		0,
	];
	vframe.extend_from_slice(nalus);
	write_tag(&mut keyframe, super::flv::TAG_VIDEO, 0, &vframe);
	(headers, keyframe)
}

/// One encoder session: sequence headers (after the file header when `header`), then `frames`
/// video frames 40ms apart whose composition offsets reorder like B-frames, interleaved with AAC
/// frames up to 300ms earlier in PTS, the way a muxer leads audio.
pub(crate) fn session(header: bool, start_ms: u32, frames: u32) -> Vec<u8> {
	let mut out = if header { flv_header(0x05) } else { Vec::new() };

	let mut vseq = vec![
		(super::flv::FRAME_TYPE_KEY << 4) | super::flv::VIDEO_CODEC_AVC,
		super::flv::AVC_SEQUENCE_HEADER,
		0,
		0,
		0,
	];
	vseq.extend_from_slice(&avcc());
	write_tag(&mut out, super::flv::TAG_VIDEO, start_ms, &vseq);
	let mut aseq = vec![super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_SEQUENCE_HEADER];
	aseq.extend_from_slice(&ASC);
	write_tag(&mut out, super::flv::TAG_AUDIO, start_ms, &aseq);

	for i in 0..frames {
		let dts = start_ms + i * 40;
		let frame_type = if i % 25 == 0 {
			super::flv::FRAME_TYPE_KEY
		} else {
			super::flv::FRAME_TYPE_INTER
		};
		// IPBPB...: P-frames present two slots late and the B-frames between them step back.
		let cts: u8 = match i % 25 {
			0 => 40,
			j if j % 2 == 1 => 80,
			_ => 0,
		};
		let mut video = vec![
			(frame_type << 4) | super::flv::VIDEO_CODEC_AVC,
			super::flv::AVC_NALU,
			0,
			0,
			cts,
		];
		video.extend_from_slice(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);
		write_tag(&mut out, super::flv::TAG_VIDEO, dts, &video);

		let mut audio = vec![super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_RAW];
		audio.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
		write_tag(&mut out, super::flv::TAG_AUDIO, dts + 20 - start_ms.min(300), &audio);
	}
	out
}

/// What an FLV import published, and the wall-clock window its first chunk arrived in.
pub(crate) struct Imported {
	pub(crate) published: std::collections::BTreeMap<String, Vec<u128>>,
	pub(crate) video: String,
	/// The root clock the catalog advertised.
	pub(crate) clock: ::hang::catalog::Clock,
	pub(crate) arrival: std::ops::RangeInclusive<kio::clock::Wall>,
	/// Why a chunk was refused, if one was.
	pub(crate) refused: Option<moq_mux::Error>,
}

/// Import `chunks` in order on a catalog with the default clock, stopping at the first refused
/// chunk.
pub(crate) async fn import(chunks: &[Vec<u8>]) -> Imported {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());

	let before = kio::clock::wall();
	let mut after = before;
	let mut refused = None;
	for (i, chunk) in chunks.iter().enumerate() {
		if let Err(err) = importer.decode(chunk) {
			refused = Some(err);
			break;
		}
		if i == 0 {
			after = kio::clock::wall();
		}
	}
	let _finished = importer.finish().unwrap();

	let snapshot = catalog.snapshot();
	Imported {
		published: super::media::published(&consumer, &snapshot).await,
		video: snapshot.video.renditions.keys().next().unwrap().clone(),
		clock: snapshot.sync.clock.expect("the catalog advertises a clock"),
		arrival: before..=after,
		refused,
	}
}

/// An audio-only FLV of raw AAC frames configured by `asc`, at `timestamps` (ms).
pub(crate) fn aac_tags_with(asc: &[u8], timestamps: &[u32]) -> Vec<u8> {
	let mut out = flv_header(0x04);
	let mut seq = vec![super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_SEQUENCE_HEADER];
	seq.extend_from_slice(asc);
	write_tag(&mut out, super::flv::TAG_AUDIO, 0, &seq);
	for &timestamp in timestamps {
		write_tag(
			&mut out,
			super::flv::TAG_AUDIO,
			timestamp,
			&[super::flv::AAC_AUDIO_TAG_HEADER, super::flv::AAC_RAW, 0xde, 0xad],
		);
	}
	out
}

/// AudioSpecificConfig for AAC-LC, 48 kHz, stereo: 1024 samples, 21.333 ms, a packet.
pub(crate) const ASC_48K: [u8; 2] = [0x11, 0x90];

/// An `onMetaData` tag stating 30 fps, 2500 kbps of video, and 128 kbps of audio.
pub(crate) fn metadata_body() -> Vec<u8> {
	let mut body = b"\x02\x00\x0aonMetaData\x08\x00\x00\x00\x03".to_vec();
	for (name, value) in [
		("framerate", 30.0f64),
		("videodatarate", 2500.0),
		("audiodatarate", 128.0),
	] {
		body.extend_from_slice(&(name.len() as u16).to_be_bytes());
		body.extend_from_slice(name.as_bytes());
		body.push(0);
		body.extend_from_slice(&value.to_be_bytes());
	}
	body.extend_from_slice(&[0, 0, 9]);
	body
}
