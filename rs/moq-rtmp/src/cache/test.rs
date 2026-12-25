use bytes::Bytes;

use super::{HeaderCache, MAX_SIZE, MAX_TRACKS};
use crate::{Message, MessageKind, flv};

const KEY: u8 = 1;
const INTER: u8 = 2;

const START: u8 = 0;
const FRAMES: u8 = 1;
const END: u8 = 2;
const FRAMES_X: u8 = 3;
const CONFIG: u8 = 4;
const AUDIO_MULTI: u8 = 5;
const VIDEO_MULTI: u8 = 6;

const ONE: u8 = 0;
const MANY: u8 = 1;
const MANY_CODECS: u8 = 2;

const ASC: &[u8] = &[0x12, 0x10];
const OPUS_HEAD: &[u8] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
const AV1C: &[u8] = &[0x81, 0x04, 0x0c, 0x00];
const IDR: &[u8] = &[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
/// `IDR` behind a composition time of zero.
const IDR_CTS: &[u8] = &[0, 0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];

/// An avcC that differs by level.
fn avcc(level: u8) -> Vec<u8> {
	let mut out = vec![1, 0x42, 0xc0, level, 0xff, 0xe1, 0, 4, 0x67, 0x42, 0xc0, level];
	out.extend_from_slice(&[1, 0, 4, 0x68, 0xce, 0x3c, 0x80]);
	out
}

const VPS: &[u8] = &[
	0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
	0x00, 0x5d, 0x95, 0x98, 0x09,
];
const SPS: &[u8] = &[
	0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0xa0,
	0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0, 0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00,
	0x00, 0x03, 0x00, 0x3c, 0x10,
];
const PPS: &[u8] = &[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
/// An H.265 IDR behind a composition time of zero.
const HEVC_IDR_CTS: &[u8] = &[0, 0, 0, 0, 0, 0, 4, 0x26, 0x01, 0x88, 0x84];

fn hvcc() -> Vec<u8> {
	let mut out = vec![
		1, 1, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x5d, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 0x0f, 3,
	];
	for (kind, nal) in [(32, VPS), (33, SPS), (34, PPS)] {
		out.extend_from_slice(&[0x80 | kind, 0, 1, 0, nal.len() as u8]);
		out.extend_from_slice(nal);
	}
	out
}

fn video(body: impl Into<Vec<u8>>) -> Message {
	Message::new(MessageKind::Video, Bytes::from(body.into()), 7)
}

fn audio(body: impl Into<Vec<u8>>) -> Message {
	Message::new(MessageKind::Audio, Bytes::from(body.into()), 7)
}

fn data(values: &[&str]) -> Message {
	let mut body = Vec::new();
	for value in values {
		body.push(2);
		body.extend_from_slice(&(value.len() as u16).to_be_bytes());
		body.extend_from_slice(value.as_bytes());
	}
	Message::new(MessageKind::Data, Bytes::from(body), 7)
}

/// The first byte of an enhanced body.
fn video_ex(frame: u8, packet: u8) -> u8 {
	0x80 | (frame << 4) | packet
}

fn audio_ex(packet: u8) -> u8 {
	(9 << 4) | packet
}

fn single(first: u8, fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
	[&[first][..], fourcc, payload].concat()
}

fn multi(first: u8, layout: u8, packet: u8, tracks: &[(u8, &[u8; 4], &[u8])]) -> Vec<u8> {
	let mut body = vec![first, (layout << 4) | packet];
	if layout != MANY_CODECS {
		body.extend_from_slice(tracks[0].1);
	}
	for (id, fourcc, payload) in tracks {
		if layout == MANY_CODECS {
			body.extend_from_slice(*fourcc);
		}
		body.push(*id);
		if layout != ONE {
			body.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
		}
		body.extend_from_slice(payload);
	}
	body
}

fn multi_video(layout: u8, tracks: &[(u8, &[u8; 4], &[u8])]) -> Message {
	video(multi(video_ex(KEY, VIDEO_MULTI), layout, START, tracks))
}

#[derive(Debug, PartialEq)]
enum Class {
	Header,
	Keyframe,
	Other,
}

fn class(message: &Message) -> Class {
	match (message.is_sequence_header(), message.is_video_keyframe()) {
		(true, false) => Class::Header,
		(false, true) => Class::Keyframe,
		(false, false) => Class::Other,
		(true, true) => panic!("both a header and a keyframe: {message:?}"),
	}
}

fn legacy_avc_header(level: u8) -> Vec<u8> {
	[&[0x17, 0, 0, 0, 0][..], &avcc(level)].concat()
}

/// Every supported framing, with its class.
fn messages() -> Vec<(Message, Class)> {
	let (avcc, hvcc) = (avcc(0x1f), hvcc());
	let mut out = vec![
		(video(legacy_avc_header(0x1f)), Class::Header),
		(video([&[0x17, 1, 0, 0, 0][..], IDR].concat()), Class::Keyframe),
		(video([&[0x27, 1, 0, 0, 0][..], IDR].concat()), Class::Other),
		(video([0x17, 2, 0, 0, 0]), Class::Other),
		(audio([&[0xaf, 0][..], ASC].concat()), Class::Header),
		(audio([0xaf, 1, 0xde, 0xad]), Class::Other),
		(audio(single(audio_ex(START), b"mp4a", ASC)), Class::Header),
		(audio(single(audio_ex(START), b"Opus", OPUS_HEAD)), Class::Header),
		(audio(single(audio_ex(FRAMES), b"Opus", &[0xfc])), Class::Other),
		(audio(single(audio_ex(CONFIG), b"Opus", &[1, 2, 3])), Class::Other),
		(video(single(video_ex(KEY, CONFIG), b"hvc1", &[2, 0, 9])), Class::Other),
	];
	for (fourcc, record, frame) in [
		(b"avc1", &avcc[..], IDR_CTS),
		(b"hvc1", &hvcc, HEVC_IDR_CTS),
		(b"av01", AV1C, &[0x12, 0]),
		(b"vp09", &[1, 0, 0, 0], &[0x82, 0x49, 0x83, 0x42]),
	] {
		out.push((video(single(video_ex(KEY, START), fourcc, record)), Class::Header));
		for packet in [FRAMES, FRAMES_X] {
			out.push((video(single(video_ex(KEY, packet), fourcc, frame)), Class::Keyframe));
			out.push((video(single(video_ex(INTER, packet), fourcc, frame)), Class::Other));
		}
		out.push((video(single(video_ex(KEY, END), fourcc, &[])), Class::Other));
	}
	for layout in [ONE, MANY, MANY_CODECS] {
		let count = if layout == ONE { 1 } else { 2 };
		let records: &[(u8, &[u8; 4], &[u8])] = &[(1, b"avc1", &avcc), (2, b"avc1", &avcc)];
		let frames: &[(u8, &[u8; 4], &[u8])] = &[(1, b"avc1", IDR_CTS), (2, b"avc1", IDR_CTS)];
		let heads: &[(u8, &[u8; 4], &[u8])] = &[(1, b"Opus", OPUS_HEAD), (2, b"Opus", OPUS_HEAD)];
		let key = video_ex(KEY, VIDEO_MULTI);
		let inter = video_ex(INTER, VIDEO_MULTI);
		out.push((video(multi(key, layout, START, &records[..count])), Class::Header));
		out.push((video(multi(key, layout, FRAMES, &frames[..count])), Class::Keyframe));
		out.push((video(multi(key, layout, FRAMES_X, &frames[..count])), Class::Keyframe));
		out.push((video(multi(inter, layout, FRAMES, &frames[..count])), Class::Other));
		let first = audio_ex(AUDIO_MULTI);
		out.push((audio(multi(first, layout, START, &heads[..count])), Class::Header));
		out.push((audio(multi(first, layout, FRAMES, &heads[..count])), Class::Other));
	}
	out
}

#[test]
fn classifies_every_framing() {
	for (message, want) in messages() {
		assert_eq!(class(&message), want, "{message:?}");
	}
	assert_eq!(class(&data(&["onMetaData"])), Class::Other);
}

/// The kind decides how a body is read: an enhanced video header is an enhanced audio one too.
#[test]
fn reads_a_body_by_its_kind() {
	let body = single(0x90, b"hvc1", &[1]);
	assert!(video(body.clone()).is_sequence_header());
	let mut message = video(body);
	message.kind = MessageKind::Data;
	assert_eq!(class(&message), Class::Other);
}

#[tokio::test(start_paused = true)]
async fn malformed_bodies_are_neither() {
	let avcc = avcc(0x1f);
	let key = video_ex(KEY, VIDEO_MULTI);
	let frames = [(1, b"avc1", IDR_CTS), (2, b"avc1", IDR_CTS)];

	// Each body with the length its framing needs.
	let mut bodies = vec![
		(video(legacy_avc_header(0x1f)), 5),
		(video([&[0x17, 1, 0, 0, 0][..], IDR].concat()), 5),
		(audio([&[0xaf, 0][..], ASC].concat()), 2),
		(video(single(video_ex(KEY, START), b"avc1", &avcc)), 5),
		// The composition time is framing too.
		(video(single(video_ex(KEY, FRAMES), b"hvc1", IDR_CTS)), 8),
		(audio(single(audio_ex(START), b"Opus", OPUS_HEAD)), 5),
		(video(multi(key, ONE, START, &[(1, b"avc1", &avcc)])), 7),
		(video(multi(key, ONE, FRAMES, &frames[..1])), 10),
	];
	// A track stating its size is needed whole.
	for layout in [MANY, MANY_CODECS] {
		for body in [
			video(multi(key, layout, START, &[(1, b"avc1", &avcc)])),
			video(multi(key, layout, FRAMES, &frames[..1])),
			audio(multi(audio_ex(AUDIO_MULTI), layout, START, &[(1, b"Opus", OPUS_HEAD)])),
		] {
			let len = body.data.len();
			bodies.push((body, len));
		}
	}
	for (message, needed) in bodies {
		assert_ne!(class(&message), Class::Other, "{message:?}");
		for len in 0..needed {
			let mut cut = message.clone();
			cut.data.truncate(len);
			assert_eq!(class(&cut), Class::Other, "{len} bytes of {message:?}");
		}
	}

	for layout in [MANY, MANY_CODECS] {
		// Whole tracks ahead of the damage don't save the message.
		let mut body = multi(key, layout, START, &[(1, b"avc1", &avcc), (2, b"avc1", &avcc)]);
		body.pop();
		assert_malformed(video(body));
		let mut body = multi(key, layout, START, &[(1, b"avc1", &avcc)]);
		body.push(0);
		assert_malformed(video(body));
		// No tracks at all.
		assert_malformed(video(multi(key, layout, START, &[(1, b"avc1", &[])])[..6].to_vec()));
		// Coded frames too short for a composition time.
		let short: [(u8, &[u8; 4], &[u8]); 2] = [frames[0], (2, b"avc1", &[0, 0])];
		assert_malformed(video(multi(key, layout, FRAMES, &short)));
	}

	// Multitrack framing inside itself, and layouts that do not exist.
	for layout in [ONE, MANY, MANY_CODECS] {
		assert_malformed(video(multi(key, layout, VIDEO_MULTI, &[(1, b"avc1", &avcc)])));
		assert_malformed(audio(multi(
			audio_ex(AUDIO_MULTI),
			layout,
			AUDIO_MULTI,
			&[(1, b"mp4a", ASC)],
		)));
	}
	for layout in [3, 15] {
		assert_malformed(video(multi(key, layout, START, &[(1, b"avc1", &avcc)])));
		assert_malformed(audio(multi(audio_ex(AUDIO_MULTI), layout, START, &[(1, b"mp4a", ASC)])));
	}
}

/// The bytes OBS sends for a second video track, whose multitrack type is not the audio one.
#[test]
fn video_and_audio_number_multitrack_apart() {
	let obs = |first| video([&[first, 0x00][..], b"avc1", &[1], &avcc(0x1f)].concat());
	assert_eq!(class(&obs(0x96)), Class::Header);
	// An MPEG-2 TS sequence start.
	assert_eq!(class(&obs(0x95)), Class::Other);
	let mut audio = obs(0x95);
	audio.kind = MessageKind::Audio;
	assert_eq!(class(&audio), Class::Header);
}

/// Refused here and by moq-mux.
#[track_caller]
fn assert_malformed(message: Message) {
	assert_eq!(class(&message), Class::Other, "{message:?}");
	let mut cache = HeaderCache::default();
	cache.observe(&message);
	assert!(cache.snapshot().is_empty(), "{message:?}");
	Mux::new().push(&message).unwrap_err();
}

fn observed<'a>(messages: impl IntoIterator<Item = &'a Message>) -> HeaderCache {
	let mut cache = HeaderCache::default();
	for message in messages {
		cache.observe(message);
	}
	cache
}

#[test]
fn snapshots_metadata_then_video_then_audio() {
	let aac = audio([&[0xaf, 0][..], ASC].concat());
	let avc = video(legacy_avc_header(0x1f));
	let meta = data(&["@setDataFrame", "onMetaData"]);
	let mut cache = HeaderCache::default();
	assert_eq!(cache.snapshot(), []);

	cache.observe(&aac);
	assert_eq!(
		(cache.has_metadata(), cache.has_video_header(), cache.has_audio_header()),
		(false, false, true)
	);
	cache.observe(&avc);
	cache.observe(&data(&["onMetaData"]));
	cache.observe(&meta);
	// Neither other scripts nor coded media are kept.
	cache.observe(&data(&["onCaptionInfo"]));
	cache.observe(&data(&["@setDataFrame", "onCuePoint"]));
	cache.observe(&video([&[0x17, 1, 0, 0, 0][..], IDR].concat()));
	cache.observe(&audio([0xaf, 1, 0xde, 0xad]));
	assert_eq!(cache.snapshot(), [meta, avc, aac]);
	assert!(cache.has_metadata() && cache.has_video_header() && cache.has_audio_header());
}

#[test]
fn a_codec_switch_replaces_the_track_header() {
	let hevc = video(single(video_ex(KEY, START), b"hvc1", &hvcc()));
	let avc = video(single(video_ex(KEY, START), b"avc1", &avcc(0x1f)));
	let legacy = video(legacy_avc_header(0x1f));
	let explicit = multi_video(ONE, &[(0, b"av01", AV1C)]);
	for [old, new] in [
		[&hevc, &avc],
		[&avc, &hevc],
		[&legacy, &hevc],
		[&hevc, &legacy],
		[&legacy, &explicit],
	] {
		assert_eq!(observed([old, new]).snapshot().iter().collect::<Vec<_>>(), [new]);
	}
}

#[test]
fn tracks_sharing_a_message_are_replaced_alone() {
	let (old, new) = (avcc(0x1f), avcc(0x1e));
	let hevc = hvcc();
	let one = |id, fourcc, record: &[u8]| multi_video(ONE, &[(id, fourcc, record)]);
	for layout in [MANY, MANY_CODECS] {
		let both = multi_video(layout, &[(3, b"avc1", &old), (9, b"avc1", &old)]);
		assert_eq!(
			observed([&both]).snapshot(),
			[one(3, b"avc1", &old), one(9, b"avc1", &old)]
		);

		let second = multi_video(layout, &[(9, b"hvc1", &hevc)]);
		assert_eq!(
			observed([&both, &second]).snapshot(),
			[one(3, b"avc1", &old), second.clone()]
		);
		let first = multi_video(layout, &[(3, b"avc1", &new), (4, b"avc1", &new)]);
		assert_eq!(
			observed([&both, &first]).snapshot(),
			[one(3, b"avc1", &new), one(4, b"avc1", &new), one(9, b"avc1", &old)]
		);
	}

	// Each track keeps its own codec, and audio ids are apart from video ones.
	let mixed = multi_video(MANY_CODECS, &[(0, b"avc1", &old), (1, b"hvc1", &hevc)]);
	let heads = audio(multi(
		audio_ex(AUDIO_MULTI),
		MANY_CODECS,
		START,
		&[(0, b"mp4a", ASC), (1, b"Opus", OPUS_HEAD)],
	));
	let one_audio =
		|id, fourcc, record: &[u8]| audio(multi(audio_ex(AUDIO_MULTI), ONE, START, &[(id, fourcc, record)]));
	assert_eq!(
		observed([&heads, &mixed]).snapshot(),
		[
			one(0, b"avc1", &old),
			one(1, b"hvc1", &hevc),
			one_audio(0, b"mp4a", ASC),
			one_audio(1, b"Opus", OPUS_HEAD),
		]
	);
}

#[test]
fn holds_the_configuration_beside_the_header() {
	let color = |first: u8| video(single(video_ex(KEY, CONFIG), b"hvc1", &[2, 0, 9, first]));
	let layout = audio(single(audio_ex(CONFIG), b"Opus", &[1, 6]));
	let hevc = video(single(video_ex(KEY, START), b"hvc1", &hvcc()));
	let mut cache = observed([&color(1), &layout]);
	assert!(!cache.has_video_header() && !cache.has_audio_header());
	cache.observe(&hevc);
	cache.observe(&color(2));
	assert_eq!(cache.snapshot(), [hevc.clone(), color(2), layout.clone()]);
	// A header for the same codec keeps it, and one for another drops it.
	cache.observe(&hevc);
	assert_eq!(cache.snapshot(), [hevc, color(2), layout.clone()]);
	let avc = video(legacy_avc_header(0x1f));
	cache.observe(&avc);
	assert_eq!(cache.snapshot(), [avc, layout]);

	for layout in [MANY, MANY_CODECS] {
		let key = video_ex(KEY, VIDEO_MULTI);
		let both = multi(key, layout, CONFIG, &[(1, b"hvc1", &[1]), (2, b"hvc1", &[2])]);
		let first = video(multi(key, ONE, CONFIG, &[(1, b"hvc1", &[3])]));
		let second = video(multi(key, ONE, CONFIG, &[(2, b"hvc1", &[2])]));
		assert_eq!(observed([&video(both), &first]).snapshot(), [first, second]);
	}
}

/// Configuration takes no room from the headers.
#[test]
fn configuration_is_bounded_apart_from_headers() {
	let tracks: Vec<(u8, &[u8; 4], &[u8])> = (0..=u8::MAX).map(|id| (id, b"hvc1", &[1][..])).collect();
	let mut cache = HeaderCache::default();
	for packet in [CONFIG, START] {
		cache.observe(&video(multi(video_ex(KEY, VIDEO_MULTI), MANY, packet, &tracks)));
	}
	assert!(cache.has_video_header());
	assert_eq!(cache.snapshot().len(), 2 * MAX_TRACKS);
}

#[test]
fn holds_a_bounded_number_of_headers() {
	let avcc = avcc(0x1f);
	let mut cache = HeaderCache::default();
	let tracks: Vec<(u8, &[u8; 4], &[u8])> = (0..=u8::MAX).map(|id| (id, b"avc1", &avcc[..])).collect();
	cache.observe(&multi_video(MANY, &tracks));
	assert_eq!(cache.snapshot().len(), MAX_TRACKS);

	// Audio shares the bound, and held tracks still update.
	cache.observe(&audio([&[0xaf, 0][..], ASC].concat()));
	assert!(!cache.has_audio_header());
	let new = multi_video(ONE, &[(5, b"av01", AV1C)]);
	cache.observe(&new);
	assert_eq!(cache.snapshot().len(), MAX_TRACKS);
	assert_eq!(cache.snapshot()[5], new);
}

#[test]
fn an_oversized_message_clears_what_it_replaces() {
	let fits = |len| video(single(video_ex(KEY, START), b"avc1", &vec![1; len]));
	let aac = audio([&[0xaf, 0][..], ASC].concat());
	let mut cache = observed([&aac, &data(&["onMetaData"]), &fits(MAX_SIZE)]);
	assert!(cache.has_video_header());
	cache.observe(&fits(MAX_SIZE + 1));
	assert!(!cache.has_video_header());

	cache.observe(&data(&["onMetaData", &"x".repeat(60_000), &"x".repeat(60_000)]));
	assert_eq!(cache.snapshot(), [aac]);
}

/// moq-mux's importer, fed RTMP messages.
struct Mux {
	catalog: moq_mux::catalog::Producer,
	importer: moq_mux::container::flv::Import,
}

impl Mux {
	fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::flv::Import::new(broadcast, catalog.reserve());
		importer.decode(&flv::file_header()).unwrap();
		Self { catalog, importer }
	}

	fn push(&mut self, message: &Message) -> moq_mux::Result<()> {
		let tag = match message.kind {
			MessageKind::Audio => flv::TAG_AUDIO,
			MessageKind::Video => flv::TAG_VIDEO,
			MessageKind::Data => flv::TAG_SCRIPT,
		};
		let mut body = message.data.to_vec();
		// moq-mux numbers video multitrack as audio does: https://github.com/moq-dev/moq/issues/13974
		if message.kind == MessageKind::Video && body[0] & 0x8f == 0x80 | VIDEO_MULTI {
			body[0] -= VIDEO_MULTI - AUDIO_MULTI;
			if body.get(1).is_some_and(|framing| framing & 0x0f == VIDEO_MULTI) {
				body[1] -= VIDEO_MULTI - AUDIO_MULTI;
			}
		}
		self.importer.decode(&flv::tag(tag, message.timestamp, &body))
	}

	/// The codec and configuration of every published track.
	fn tracks(&self) -> Vec<(String, Option<Bytes>)> {
		let catalog = self.catalog.snapshot();
		let video = catalog.video.renditions.values();
		let audio = catalog.audio.renditions.values();
		let mut tracks: Vec<_> = video
			.map(|config| (config.codec.to_string(), config.description.clone()))
			.chain(audio.map(|config| (config.codec.to_string(), config.description.clone())))
			.collect();
		tracks.sort();
		tracks
	}
}

/// moq-mux publishes an H.264 or H.265 track at its first keyframe, given its sequence header, so
/// whether each message acts as one shows in what it publishes.
#[tokio::test(start_paused = true)]
async fn classifies_as_moq_mux_does() {
	let (avcc, hvcc) = (avcc(0x1f), hvcc());
	let key = |frame, layout, packet, tracks: &[_]| video(multi(video_ex(frame, VIDEO_MULTI), layout, packet, tracks));
	let plain = |frame, packet, fourcc, payload: &[u8]| video(single(video_ex(frame, packet), fourcc, payload));

	// Messages for the same tracks: any header among them, then any keyframe, must publish.
	let mut groups = vec![
		(
			1,
			vec![
				video(legacy_avc_header(0x1f)),
				plain(KEY, START, b"avc1", &avcc),
				key(KEY, ONE, START, &[(0, b"avc1", &avcc[..])]),
				video([&[0x17, 1, 0, 0, 0][..], IDR].concat()),
				video([&[0x27, 1, 0, 0, 0][..], IDR].concat()),
				video([0x17, 2, 0, 0, 0]),
				plain(KEY, FRAMES, b"avc1", IDR_CTS),
				plain(KEY, FRAMES_X, b"avc1", IDR),
				plain(INTER, FRAMES, b"avc1", IDR_CTS),
				plain(INTER, FRAMES_X, b"avc1", IDR),
				plain(KEY, END, b"avc1", &[]),
			],
		),
		(
			1,
			vec![
				plain(KEY, START, b"hvc1", &hvcc),
				plain(KEY, FRAMES, b"hvc1", HEVC_IDR_CTS),
				plain(KEY, FRAMES_X, b"hvc1", &HEVC_IDR_CTS[3..]),
				plain(INTER, FRAMES, b"hvc1", HEVC_IDR_CTS),
			],
		),
	];
	for layout in [MANY, MANY_CODECS] {
		groups.push((
			2,
			vec![
				key(KEY, layout, START, &[(1, b"avc1", &avcc[..]), (2, b"avc1", &avcc)]),
				key(KEY, layout, FRAMES, &[(1, b"avc1", IDR_CTS), (2, b"avc1", IDR_CTS)]),
				key(KEY, layout, FRAMES_X, &[(1, b"avc1", IDR), (2, b"avc1", IDR)]),
				key(INTER, layout, FRAMES, &[(1, b"avc1", IDR_CTS), (2, b"avc1", IDR_CTS)]),
			],
		));
	}
	for (count, messages) in groups {
		for first in &messages {
			for second in &messages {
				let mut mux = Mux::new();
				mux.push(first).unwrap();
				mux.push(second).unwrap();
				let publishes = first.is_sequence_header() && second.is_video_keyframe();
				let want = if publishes { count } else { 0 };
				assert_eq!(mux.tracks().len(), want, "{first:?} then {second:?}");
			}
		}
	}

	// Audio and AV1 publish at their header alone, once a frame shows the headers are over.
	for (header, frame) in [
		(audio([&[0xaf, 0][..], ASC].concat()), audio([0xaf, 1, 0xde, 0xad])),
		(
			audio(single(audio_ex(START), b"Opus", OPUS_HEAD)),
			audio(single(audio_ex(FRAMES), b"Opus", &[0xfc])),
		),
	] {
		assert_eq!((class(&header), class(&frame)), (Class::Header, Class::Other));
		for (first, want) in [(&header, 1), (&frame, 0)] {
			let mut mux = Mux::new();
			mux.push(first).unwrap();
			mux.push(&frame).unwrap();
			assert_eq!(mux.tracks().len(), want, "{first:?}");
		}
	}
}

/// Replaying a snapshot ahead of a keyframe publishes the tracks the whole stream did.
#[tokio::test(start_paused = true)]
async fn moq_mux_reads_a_snapshot_as_the_stream() {
	let (old, new, hevc) = (avcc(0x1f), avcc(0x1e), hvcc());
	let heads = audio(multi(
		audio_ex(AUDIO_MULTI),
		MANY_CODECS,
		START,
		&[(0, b"mp4a", ASC), (1, b"Opus", OPUS_HEAD)],
	));
	for layout in [MANY, MANY_CODECS] {
		let mut headers = vec![
			heads.clone(),
			multi_video(layout, &[(0, b"avc1", &old), (1, b"avc1", &old), (2, b"avc1", &old)]),
			multi_video(ONE, &[(1, b"hvc1", &hevc)]),
			video(legacy_avc_header(0x1e)),
			video(multi(
				video_ex(KEY, VIDEO_MULTI),
				layout,
				CONFIG,
				&[(0, b"avc1", &[1]), (1, b"avc1", &[1])],
			)),
			audio(single(audio_ex(CONFIG), b"Opus", &[1, 2, 3])),
		];
		let keyframe = video(multi(
			video_ex(KEY, VIDEO_MULTI),
			MANY_CODECS,
			FRAMES,
			&[(0, b"avc1", IDR_CTS), (1, b"hvc1", HEVC_IDR_CTS), (2, b"avc1", IDR_CTS)],
		));
		let snapshot = observed(&headers).snapshot();
		assert_eq!(snapshot.len(), 8);

		headers.push(keyframe.clone());
		let (mut live, mut late) = (Mux::new(), Mux::new());
		for message in &headers {
			live.push(message).unwrap();
		}
		for message in snapshot.iter().chain([&keyframe]) {
			late.push(message).unwrap();
		}
		let tracks = late.tracks();
		assert_eq!(tracks, live.tracks());
		assert_eq!(tracks.len(), 5);
		for record in [&old, &new, &hevc] {
			assert!(tracks.iter().any(|(_, held)| held.as_deref() == Some(&record[..])));
		}
	}
}
