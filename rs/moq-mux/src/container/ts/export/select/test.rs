use super::*;
use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig, VideoConfig};

#[test]
fn selection_by_carriage_and_language() {
	let mut catalog = Catalog::<()>::default();
	catalog
		.video
		.renditions
		.insert("video".into(), VideoConfig::new(hang::catalog::VP9::default()));
	let mut audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	audio.lang = Some("en-GB".into());
	catalog.audio.renditions.insert("opus".into(), audio);
	let mut ts = catalog::Mpegts::default();
	let mut cue = catalog::Track::new(501);
	cue.verbatim = Some(catalog::Verbatim::new(0x86, catalog::Framing::Section));
	ts.tracks.insert("cue".into(), cue);
	for (name, stream_type, tag, data) in [
		("mpeg1", 0x01, 0, &b""[..]),
		("mpeg2", 0x02, 0, b""),
		("mpeg4", 0x10, 0, b""),
		("latm", 0x11, 0x0a, b"fra\0ENG\0"),
		("ac3", 0x06, 0x6a, b""),
		("eac3", 0x06, 0x7a, b""),
		("text", 0x06, 0x56, b"fra\0\0eng\0\0"),
		("sub", 0x06, 0x59, b"fra\0\0\0\0\0Eng\0\0\0\0\0"),
		("truncated", 0x06, 0x59, b"eng"),
		("dts", 0x86, 0x56, b""),
	] {
		let mut track = catalog::Track::new(502 + ts.tracks.len() as u16);
		track.pes_packet = Some(catalog::PesPacket::new(stream_type));
		track.descriptors.push(catalog::Descriptor {
			tag,
			data: Bytes::from_static(data),
		});
		ts.tracks.insert(name.into(), track);
	}
	let selected = |filter| {
		let mut snapshot = catalog.clone();
		let mut ts = ts.clone();
		retain(&[filter], &mut snapshot, &mut ts);
		snapshot
			.video
			.renditions
			.into_keys()
			.chain(snapshot.audio.renditions.into_keys())
			.chain(ts.tracks.into_keys())
			.collect::<Vec<_>>()
	};
	use TrackFilter::{Kind, Language};
	assert_eq!(selected(Kind(TrackKind::Video)), ["video", "mpeg1", "mpeg2", "mpeg4"]);
	assert_eq!(selected(Kind(TrackKind::Audio)), ["opus", "ac3", "eac3", "latm"]);
	assert_eq!(selected(Kind(TrackKind::Scte35)), ["cue"]);
	assert_eq!(selected(Kind(TrackKind::Teletext)), ["text"]);
	assert_eq!(
		selected(Language {
			kind: None,
			code: "eng".into()
		}),
		["latm", "sub", "text"]
	);
	assert_eq!(
		selected(Language {
			kind: Some(TrackKind::Audio),
			code: "EN".into()
		}),
		["opus"]
	);
	assert_eq!(
		selected(Language {
			kind: Some(TrackKind::Teletext),
			code: "ENG".into()
		}),
		["text"]
	);
	assert_eq!(selected(TrackFilter::Pid(501)), ["cue"]);
	assert_eq!(selected(TrackFilter::Name("dts".into())), ["dts"]);
}
