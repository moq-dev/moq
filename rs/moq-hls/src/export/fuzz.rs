//! The export of a hostile publisher's broadcast as HLS and DASH: the bodies of the `hls_export`
//! and `hls_media` fuzz targets (see [`crate::fuzz`]).

#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Poll, Wake};
use std::time::Duration;

use bytes::Bytes;
use kio::clock::Wall;
use moq_net::frame::Frame;

use super::playlist::{Segment, Snapshot, render_media};
use super::{Broadcaster, Config, Kind, segments};

/// Reads big-endian values off the front of an input, as zeros once it runs out.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
	fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	fn bytes(&mut self, len: usize) -> &'a [u8] {
		let (head, rest) = self.0.split_at(len.min(self.0.len()));
		self.0 = rest;
		head
	}

	fn u8(&mut self) -> u8 {
		self.bytes(1).first().copied().unwrap_or_default()
	}

	fn u16(&mut self) -> u16 {
		let mut value = [0; 2];
		let head = self.bytes(2);
		value[..head.len()].copy_from_slice(head);
		u16::from_be_bytes(value)
	}

	fn u64(&mut self) -> u64 {
		let mut value = [0; 8];
		let head = self.bytes(8);
		value[..head.len()].copy_from_slice(head);
		u64::from_be_bytes(value)
	}
}

/// The init hashes a listed segment may map, the rendition's own first.
const MAPS: [&str; 3] = ["0123abcd", "00000000", "11111111"];

/// See [`crate::fuzz::hls_media`].
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub(crate) fn hls_media(data: &[u8]) -> bool {
	let mut input = Reader(data);
	let target_duration = input.u64();
	let media_sequence = input.u64();
	let discontinuity_sequence = input.u64();
	let flags = input.u8();
	let query = input.u8();
	let query = String::from_utf8_lossy(input.bytes(query.into())).into_owned();

	let mut segments = Vec::new();
	while !input.is_empty() {
		let segment = input.u64();
		let duration = Duration::from_nanos(input.u64());
		let bits = input.u8();
		let since_epoch = Duration::from_nanos(input.u64());
		segments.push(Segment {
			segment,
			tag: "ab12cd34".into(),
			map: match bits >> 3 & 3 {
				0 | 3 => None,
				index => Some(MAPS[usize::from(index)].into()),
			},
			duration,
			gap: bits & 1 != 0,
			discontinuity: bits & 2 != 0,
			program_date_time: (bits & 4 != 0).then(|| Wall::UNIX_EPOCH.saturating_add(since_epoch)),
			parts: Vec::new(),
		});
	}
	let snapshot = Snapshot {
		target_duration,
		media_sequence,
		discontinuity_sequence,
		segments,
		finished: flags & 1 != 0,
		vod: false,
		generation: (flags & 2 != 0).then(|| "run-7".into()),
		part_target: None,
		hold_back: None,
		open: None,
		skip: false,
	};

	let out =
		render_media(&snapshot, MAPS[0], (flags & 4 != 0).then_some(query.as_str())).expect("a small playlist fits");
	let parsed = m3u8_rs::parse_media_playlist_res(out.as_bytes())
		.unwrap_or_else(|err| panic!("the rendered playlist does not parse: {err:?}\n{out}"));
	assert_eq!(parsed.segments.len(), snapshot.segments.len(), "{out}");
	assert_eq!(parsed.media_sequence, media_sequence, "{out}");
	assert_eq!(parsed.end_list, snapshot.finished, "{out}");
	true
}

/// A frame a hostile publisher writes: a track index, flags, a timestamp in the track's scale,
/// then a length-prefixed payload in the track's container framing.
struct Record<'a> {
	track: u8,
	/// Bit 0 opens a new group with this frame, bit 1 first moves the clock to the next armed
	/// deadline, bit 2 finishes the track after this frame, and bit 3 renders the playlists after
	/// it.
	flags: u8,
	timestamp: u64,
	payload: &'a [u8],
}

impl<'a> Record<'a> {
	const NEW_GROUP: u8 = 1;
	const ADVANCE: u8 = 2;
	const FINISH: u8 = 4;
	const RENDER: u8 = 8;

	/// Split one record off the front of `input`, or `None` once it runs out.
	fn split(input: &mut Reader<'a>) -> Option<Self> {
		if input.is_empty() {
			return None;
		}
		let track = input.u8();
		let flags = input.u8();
		let timestamp = input.u64();
		let len = input.u16();
		Some(Self {
			track,
			flags,
			timestamp,
			payload: input.bytes(len.into()),
		})
	}
}

/// The media timescales the selector's bits 1 and 2 pick among: hang's own, milliseconds, whole
/// seconds (where a tick spans the most media time), and MPEG-TS's 90 kHz.
const SCALES: [u64; 4] = [1_000_000, 1_000, 1, 90_000];

/// A publisher's media track, as the records write it.
struct Track {
	producer: Option<moq_net::track::Producer>,
	group: Option<moq_net::group::Producer>,
	scale: u64,
}

impl Track {
	fn write(&mut self, record: &Record) {
		let Some(producer) = &self.producer else { return };
		let Ok(timestamp) = moq_net::Timestamp::from_scale(record.timestamp, self.scale) else {
			return;
		};
		let frame = Frame::new(timestamp, Bytes::copy_from_slice(record.payload));
		match (&mut self.group, record.flags & Record::NEW_GROUP) {
			(Some(group), 0) => {
				// A publisher may write past what a group accepts; the export only sees what landed.
				let _ = group.write_frame(frame);
			}
			_ => {
				if let Some(group) = self.group.take() {
					let _ = group.finish();
				}
				self.group = producer.append_group(frame).ok();
			}
		}
		if record.flags & Record::FINISH != 0 {
			self.finish();
		}
	}

	fn finish(&mut self) {
		if let Some(group) = self.group.take() {
			let _ = group.finish();
		}
		if let Some(producer) = self.producer.take() {
			let _ = producer.finish();
		}
	}
}

/// The renditions a catalog names, video first in the order they sort, each with its track.
fn renditions(catalog: &[u8]) -> Vec<(Kind, String, String)> {
	let Ok(catalog) = hang::Catalog::<()>::from_slice(catalog) else {
		return Vec::new();
	};
	let video = (catalog.video.renditions.iter()).map(|(name, config)| {
		let track = config.track.clone().unwrap_or(name.clone());
		(Kind::Video, name.clone(), track)
	});
	let audio = (catalog.audio.renditions.iter()).map(|(name, config)| {
		let track = config.track.clone().unwrap_or(name.clone());
		(Kind::Audio, name.clone(), track)
	});
	video.chain(audio).collect()
}

/// Records whether anything woke the export since the flag was last cleared.
#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Release);
	}
}

/// A recording cursor over one rendition's segments.
enum Cursor {
	/// The rendition is not listed yet.
	Unopened,
	Reading(Box<segments::Consumer>),
	/// It failed, and the recording gave up on it.
	Failed,
}

/// A viewer of every rendition the catalog names: its playlists and a recording cursor over its
/// segments, as a player and an archive read them.
struct Viewer {
	broadcaster: Broadcaster,
	driver: super::Driver,
	renditions: Vec<(Kind, String)>,
	cursors: Vec<Cursor>,
	/// The segments with media each rendition's cursor has read.
	read: Vec<usize>,
	/// Renders left before the end's: each costs as much as the playlists list, so a bound on
	/// them keeps an input's work linear in its length.
	renders: usize,
	woken: Arc<Woken>,
	waiter: kio::Waiter,
}

impl Viewer {
	/// Passes a step runs at most, so a task that wakes itself every poll costs bounded work.
	const PASSES: usize = 64;

	/// Renders the records may ask for.
	const RENDERS: usize = 8;

	fn new(broadcaster: Broadcaster, driver: super::Driver, renditions: Vec<(Kind, String)>) -> Self {
		let woken = Arc::new(Woken::default());
		let waiter = kio::Waiter::new(woken.clone().into());
		let cursors = renditions.iter().map(|_| Cursor::Unopened).collect();
		let read = vec![0; renditions.len()];
		Self {
			broadcaster,
			driver,
			renditions,
			cursors,
			read,
			renders: Self::RENDERS,
			woken,
			waiter,
		}
	}

	/// Run the export and read every rendition's segments until nothing wakes them, first
	/// rendering the playlists when asked and any renders are left.
	fn step(&mut self, render: bool) {
		if render && self.renders > 0 {
			self.renders -= 1;
			self.render();
		}
		for _ in 0..Self::PASSES {
			self.woken.0.store(false, Ordering::Release);
			let _ = self.driver.poll(&self.waiter);
			self.read();
			if !self.woken.0.load(Ordering::Acquire) {
				break;
			}
		}
	}

	/// Render the master playlist, the DASH manifest, and every media playlist, checking each
	/// HLS playlist parses.
	#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
	fn render(&self) {
		let master = self.broadcaster.master_playlist(None);
		if let Err(err) = m3u8_rs::parse_master_playlist_res(master.as_bytes()) {
			panic!("the master playlist does not parse: {err:?}\n{master}");
		}
		let _ = self.broadcaster.manifest(None);
		for (kind, name) in &self.renditions {
			if let Some(rendition) = self.broadcaster.rendition(*kind, name)
				&& let Ok(Some(playlist)) = rendition.media_playlist(None)
				&& let Err(err) = m3u8_rs::parse_media_playlist_res(playlist.as_bytes())
			{
				panic!("the {name} playlist does not parse: {err:?}\n{playlist}");
			}
		}
	}

	/// Read each listed rendition's segments as far as they are ready.
	fn read(&mut self) {
		for (((kind, name), cursor), read) in self.renditions.iter().zip(&mut self.cursors).zip(&mut self.read) {
			let Some(rendition) = self.broadcaster.rendition(*kind, name) else {
				continue;
			};
			if let Cursor::Unopened = cursor {
				*cursor = Cursor::Reading(Box::new(rendition.segments()));
			}
			let Cursor::Reading(segments) = cursor else { continue };
			loop {
				match segments.poll_next(&self.waiter) {
					Poll::Ready(Ok(Some(segment))) => *read += usize::from(segment.media.is_some()),
					Poll::Ready(Ok(None)) | Poll::Pending => break,
					// A failed fetch or transmux leaves the cursor in place for a retry, which
					// fails the same way on the same media, so the recording gives up.
					Poll::Ready(Err(_)) => {
						*cursor = Cursor::Failed;
						break;
					}
				}
			}
		}
	}
}

/// See [`crate::fuzz::hls_export`].
pub(crate) fn hls_export(data: &[u8]) -> bool {
	let mut input = Reader(data);
	let selector = input.u8();
	let length = input.u16();
	let json = input.bytes(length.into());

	let clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START);
	let _entered = clock.enter();
	// Nothing here runs the origin's timers; its driver is held only so the origin stays open.
	let (origin, origin_driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let broadcast = moq_net::broadcast::Info::new().produce();

	// Uncompressed: inflating a compressed group is moq-net's, ahead of any catalog parser.
	let info = hang::Catalog::default_track_info().with_compression(moq_net::track::Compression::None);
	let catalog_track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, info)
		.expect("a fresh broadcast has no catalog");
	let catalog_group = catalog_track
		.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::copy_from_slice(json)))
		.expect("a fresh catalog track takes a group");

	let scale = SCALES[usize::from(selector >> 1 & 3)];
	let named = renditions(json);
	let mut tracks: Vec<Track> = named
		.iter()
		.map(|(_, _, track)| Track {
			producer: broadcast.create_track(
				track.as_str(),
				hang::container::track_info(0).with_timescale(moq_net::Timescale::new(scale).expect("a nonzero scale")),
			),
			group: None,
			scale,
		})
		.collect();

	let mut config = Config::default();
	// Bit 0 numbers the grid on a fallback interval when the catalog declares none.
	if selector & 1 != 0 {
		config.fallback_interval = Some(Duration::from_secs(2));
	}
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (broadcaster, driver) = Broadcaster::new(source, config);
	let renditions = named.into_iter().map(|(kind, name, _)| (kind, name)).collect();
	let mut viewer = Viewer::new(broadcaster, driver, renditions);
	viewer.step(false);

	while let Some(record) = Record::split(&mut input) {
		if record.flags & Record::ADVANCE != 0
			&& let Some(next) = clock.next()
		{
			clock.advance(next);
		}
		if !tracks.is_empty() {
			let index = usize::from(record.track) % tracks.len();
			tracks[index].write(&record);
		}
		viewer.step(record.flags & Record::RENDER != 0);
	}
	// The live edge, as a player joining now sees it.
	viewer.render();

	for track in &mut tracks {
		track.finish();
	}
	let _ = catalog_group.finish();
	let _ = catalog_track.finish();
	broadcast.close();
	drop(origin);
	drop(origin_driver);

	// Each step fires at least one deadline and a periodic one rearms, so bound the steps rather
	// than run the clock out.
	viewer.step(false);
	for _ in 0..64 {
		let Some(next) = clock.next() else { break };
		clock.advance(next);
		viewer.step(false);
	}
	// The ended broadcast, as a player or archive reads it back.
	viewer.render();
	!viewer.read.is_empty() && viewer.read.iter().all(|&read| read > 0)
}

/// A legacy-framed frame: its varint timestamp in microseconds, then `payload`.
fn legacy(micros: u64, payload: &[u8]) -> Vec<u8> {
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: moq_net::Timestamp::from_micros(micros).expect("a seed time"),
		payload: Bytes::copy_from_slice(payload),
	}
	.encode(&mut buf)
	.expect("a seed frame encodes");
	buf.to_vec()
}

/// One record of a seed, at hang's microsecond scale.
fn record(out: &mut Vec<u8>, track: u8, flags: u8, micros: u64, payload: &[u8]) {
	let payload = legacy(micros, payload);
	out.extend_from_slice(&[track, flags]);
	out.extend_from_slice(&micros.to_be_bytes());
	let len = u16::try_from(payload.len()).expect("a seed payload fits a u16 length");
	out.extend_from_slice(&len.to_be_bytes());
	out.extend_from_slice(&payload);
}

/// A VP8 keyframe whose 320x240 geometry is only known inline, and an inter frame.
const KEYFRAME: &[u8] = &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00];
const INTER: &[u8] = &[0x31, 0x00, 0x00];

/// A VP8 and Opus broadcast on a two-second join interval, its root clock putting PTS zero at
/// `wall` seconds past the moq epoch when given.
fn broadcast(wall: Option<u64>) -> Vec<u8> {
	use hang::catalog::{AudioCodec, AudioConfig, Clock, Container, VideoCodec, VideoConfig};

	let mut catalog = hang::Catalog::<()>::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	catalog.sync.clock =
		wall.map(|secs| Clock::new(moq_net::Timestamp::from_secs(secs).expect("a seed wall")).expect("a seed clock"));
	let mut video = VideoConfig::new(VideoCodec::VP8);
	video.container = Container::Legacy;
	video.coded_width = Some(320);
	video.coded_height = Some(240);
	video.framerate = Some(30.0);
	catalog.video.renditions.insert("video".into(), video);
	let mut audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	audio.container = Container::Legacy;
	catalog.audio.renditions.insert("audio".into(), audio);
	let json = catalog.to_json().expect("a seed catalog serializes").into_bytes();

	let mut data = vec![0];
	data.extend_from_slice(&u16::try_from(json.len()).expect("a seed catalog fits").to_be_bytes());
	data.extend_from_slice(&json);
	let (group, advance) = (Record::NEW_GROUP, Record::ADVANCE);
	for gop in 0..4u64 {
		let start = gop * 2_000_000;
		record(&mut data, 0, group | advance | Record::RENDER, start, KEYFRAME);
		record(&mut data, 0, 0, start + 1_000_000, INTER);
		record(&mut data, 1, group, start, &[0xfc, 0xff, 0xfe]);
		record(&mut data, 1, group | advance, start + 1_000_000, &[0xfc, 0xff, 0xfe]);
	}
	data
}

/// The greatest whole second past the moq epoch that [`Wall`] still holds.
fn last_wall_second() -> u64 {
	let last = Wall::UNIX_EPOCH.saturating_add(Duration::MAX);
	last.checked_duration_since(moq_net::clock::EPOCH)
		.expect("the moq epoch is within Wall")
		.as_secs()
}

/// A media playlist input: its header, then each `(segment, duration, bits, since UNIX epoch)`.
fn media(header: [u64; 3], flags: u8, query: &[u8], segments: &[(u64, Duration, u8, Duration)]) -> Vec<u8> {
	let mut data: Vec<u8> = header.iter().flat_map(|value| value.to_be_bytes()).collect();
	data.push(flags);
	data.push(u8::try_from(query.len()).expect("a seed query fits"));
	data.extend_from_slice(query);
	for (segment, duration, bits, since) in segments {
		data.extend_from_slice(&segment.to_be_bytes());
		data.extend_from_slice(
			&u64::try_from(duration.as_nanos())
				.expect("a seed duration")
				.to_be_bytes(),
		);
		data.push(*bits);
		data.extend_from_slice(&u64::try_from(since.as_nanos()).expect("a seed time").to_be_bytes());
	}
	data
}

/// Seeds for both targets: a VP8 and Opus broadcast, plain and with its root clock at the last
/// second [`Wall`] holds, and media playlists with gaps, discontinuities, a reconfigure, and a
/// program date time at the end of [`Wall`]'s range.
pub(crate) fn seeds() -> Vec<(&'static str, Vec<u8>)> {
	let second = Duration::from_secs(1);
	let at = |secs: u64| Duration::from_secs(1_751_846_400 + secs);
	let end = Duration::from_nanos(u64::MAX) - second / 2;
	vec![
		("hls_export", broadcast(None)),
		("hls_export", broadcast(Some(last_wall_second()))),
		(
			"hls_media",
			media(
				[2, 10, 0],
				4,
				b"jwt=abc.def",
				&[
					(10, 2 * second, 4, at(0)),
					(11, Duration::ZERO, 1 | 4, at(2)),
					(12, 2 * second, 2 | 4 | 1 << 3, at(10)),
					(13, 2 * second, 4, at(12)),
				],
			),
		),
		(
			"hls_media",
			media([1, 0, 3], 1 | 2, b"", &[(0, second, 4, end), (1, second, 4, end)]),
		),
	]
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A seed's root clock sits at [`Wall`]'s last second, so a segment's program date time plus
	/// its duration passes the end of the range.
	#[test]
	fn the_last_wall_second_is_at_the_end() {
		let last = moq_net::clock::EPOCH + Duration::from_secs(last_wall_second());
		assert!(last.checked_add(Duration::from_secs(1)).is_none());
	}
}
