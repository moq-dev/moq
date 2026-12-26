//! The `mux_export` target: a hostile publisher's catalog and track frames, read back out through the
//! fMP4, Matroska, and FLV exporters a relay or gateway serves them with.

#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use moq_net::frame::Frame;

use crate::catalog::{CatalogFormat, Consumer as Catalog, Subscribing};
use crate::container::{Delay, flv, fmp4, mkv};

/// The exporters, picked by the low two bits of the leading byte.
enum Export {
	Fmp4(Box<fmp4::Export<Catalog>>),
	Mkv(Box<mkv::Export<Catalog>>),
	Flv(Box<flv::Export<Catalog>>),
}

impl Export {
	/// The exporter `selector` picks: its low two bits name fMP4, Matroska, FLV, or FLV with
	/// enhanced-RTMP multitrack, and its third bit holds groups for as long as the publisher keeps
	/// them, as a recording does, rather than skipping a superseded group at once.
	fn new(selector: u8, source: crate::Source, catalog: Catalog) -> Self {
		let delay = match selector & 4 {
			0 => Delay::default(),
			_ => Delay::default().with_max(Duration::from_secs(30)),
		};
		match selector & 3 {
			0 => Self::Fmp4(Box::new(fmp4::Export::new(source, catalog).with_delay(delay))),
			1 => Self::Mkv(Box::new(mkv::Export::new(source, catalog).with_delay(delay))),
			multitrack => Self::Flv(Box::new(
				flv::Export::new(source, catalog)
					.with_delay(delay)
					.with_multitrack(multitrack == 3),
			)),
		}
	}

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Bytes>>> {
		match self {
			Self::Fmp4(export) => export.poll_next(waiter),
			Self::Mkv(export) => export.poll_next(waiter),
			Self::Flv(export) => export.poll_next(waiter),
		}
	}

	/// Pull every chunk ready now into `out`, returning how the export ended once it has.
	fn drain(&mut self, out: &mut Vec<u8>) -> Option<crate::Result<()>> {
		loop {
			match self.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(chunk))) => out.extend_from_slice(&chunk),
				Poll::Ready(Ok(None)) => return Some(Ok(())),
				Poll::Ready(Err(err)) => return Some(Err(err)),
				Poll::Pending => return None,
			}
		}
	}

	/// Check that `out` is whole container framing, whatever the publisher sent.
	fn check(&self, out: &[u8]) {
		match self {
			Self::Fmp4(_) => check_boxes(out),
			Self::Flv(_) => check_tags(out),
			Self::Mkv(_) => check_elements(out),
		}
	}
}

/// One frame a hostile publisher writes: a track index, flags, a transport timestamp in
/// microseconds, then a length-prefixed payload in the track's container framing.
struct Record<'a> {
	track: u8,
	/// Bit 0 opens a new group with this frame, bit 1 first moves the clock to the next armed
	/// deadline, and bit 2 finishes the track after this frame.
	flags: u8,
	timestamp: u32,
	payload: &'a [u8],
}

impl<'a> Record<'a> {
	const NEW_GROUP: u8 = 1;
	const ADVANCE: u8 = 2;
	const FINISH: u8 = 4;

	/// Split one record off the front of `data`, or `None` once too few bytes remain.
	fn split(data: &mut &'a [u8]) -> Option<Self> {
		let (&[track, flags, t0, t1, t2, t3, l0, l1], rest) = data.split_first_chunk::<8>()?;
		let len = u16::from_be_bytes([l0, l1]) as usize;
		let len = len.min(rest.len());
		let (payload, rest) = rest.split_at(len);
		*data = rest;
		Some(Self {
			track,
			flags,
			timestamp: u32::from_be_bytes([t0, t1, t2, t3]),
			payload,
		})
	}
}

/// A publisher's track, as the records write it.
struct Track {
	producer: Option<moq_net::track::Producer>,
	group: Option<moq_net::group::Producer>,
}

impl Track {
	fn write(&mut self, record: &Record) {
		let Some(producer) = &self.producer else { return };
		let Ok(timestamp) = moq_net::Timestamp::from_micros(record.timestamp.into()) else {
			return;
		};
		let frame = Frame::new(timestamp, Bytes::copy_from_slice(record.payload));
		match (&mut self.group, record.flags & Record::NEW_GROUP) {
			(Some(group), 0) => {
				// A publisher may write past what a group accepts; the exporter only sees what landed.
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

/// The tracks a catalog names, in the order its renditions sort, video first.
fn tracks(catalog: &[u8]) -> Vec<String> {
	let Ok(catalog) = hang::Catalog::<()>::from_slice(catalog) else {
		return Vec::new();
	};
	let video = (catalog.video.renditions.iter()).map(|(name, config)| config.track.clone().unwrap_or(name.clone()));
	let audio = (catalog.audio.renditions.iter()).map(|(name, config)| config.track.clone().unwrap_or(name.clone()));
	video.chain(audio).collect()
}

/// A publisher's broadcast read back out through an exporter: a selector byte (see
/// `Export::new`), a big-endian `u16` catalog length, the hang catalog, then `Record`s.
///
/// The exporter starts before the first record and is polled after each, as a viewer reads a
/// live broadcast. Once the records run out every track and the broadcast end, and the clock
/// runs through the deadlines still armed. The output must be whole container framing.
pub fn mux_export(data: &[u8]) -> bool {
	let Some((&selector, rest)) = data.split_first() else {
		return false;
	};
	let Some((length, rest)) = rest.split_first_chunk::<2>() else {
		return false;
	};
	let Some((json, mut records)) = rest.split_at_checked(u16::from_be_bytes(*length) as usize) else {
		return false;
	};

	let clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START);
	let _entered = clock.enter();
	// Nothing here runs the origin's timers; the driver is held only so the origin stays open.
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let broadcast = moq_net::broadcast::Info::new().produce();

	// Uncompressed: inflating a compressed group is moq-net's, ahead of any catalog parser.
	let info = hang::Catalog::default_track_info().with_compression(moq_net::track::Compression::None);
	let catalog_track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, info)
		.expect("a fresh broadcast has no catalog");
	let catalog_group = catalog_track
		.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::copy_from_slice(json)))
		.expect("a fresh catalog track takes a group");

	let mut tracks: Vec<Track> = tracks(json)
		.into_iter()
		.map(|name| Track {
			producer: broadcast.create_track(name, hang::container::track_info(0)),
			group: None,
		})
		.collect();

	let source = crate::Source::new(origin.consume(), broadcast.consume());
	let mut open = source
		.request_catalog()
		.open(|broadcast| Ok(Subscribing::<()>::new(broadcast, CatalogFormat::Hang)))
		.into_inner();
	let Poll::Ready(Ok((_, catalog))) = open.poll_ok(&kio::Waiter::noop()) else {
		return false;
	};
	let mut export = Export::new(selector, source, catalog);

	let mut out = Vec::new();
	let mut ended = export.drain(&mut out);
	while ended.is_none()
		&& let Some(record) = Record::split(&mut records)
	{
		if record.flags & Record::ADVANCE != 0
			&& let Some(next) = clock.next()
		{
			clock.advance(next);
		}
		if !tracks.is_empty() {
			let index = record.track as usize % tracks.len();
			tracks[index].write(&record);
		}
		ended = export.drain(&mut out);
	}

	for track in &mut tracks {
		track.finish();
	}
	let _ = catalog_group.finish();
	let _ = catalog_track.finish();
	broadcast.close();
	// The origin closes too, so a lookup for a sibling the catalog names but no one announced
	// ends rather than waiting for an announcement that cannot come.
	drop(origin);
	drop(driver);

	// Each step fires at least one deadline, and a periodic one rearms, so stop after as many
	// steps as a whole run of the default delay budget could need. Only an export that has not
	// ended with no deadline left to fire is a proven hang: a run still stepping at the cap is not.
	let mut steps = 0;
	while ended.is_none() && steps < 1024 {
		ended = export.drain(&mut out);
		let Some(next) = clock.next() else { break };
		clock.advance(next);
		steps += 1;
	}
	assert!(
		ended.is_some() || steps == 1024,
		"the export waits forever on a broadcast that ended"
	);

	export.check(&out);
	matches!(ended, Some(Ok(()))) && !out.is_empty()
}

/// Assert that `data` is whole ISO BMFF boxes back to back, each size fitting what remains.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn check_boxes(mut data: &[u8]) {
	while !data.is_empty() {
		let header = data
			.first_chunk::<8>()
			.unwrap_or_else(|| panic!("an exported box header is cut short: {data:?}"));
		let size = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
			1 => {
				let large = data
					.get(8..16)
					.unwrap_or_else(|| panic!("an exported large box size is cut short"));
				u64::from_be_bytes(large.try_into().unwrap())
			}
			0 => panic!("an exported box runs to the end of the file"),
			size => size.into(),
		};
		let size = usize::try_from(size).expect("a box size fits in memory");
		assert!(size >= 8, "an exported box is smaller than its header: {size}");
		assert!(
			size <= data.len(),
			"an exported {} box of {size} bytes overruns the {} left",
			String::from_utf8_lossy(&header[4..8]),
			data.len()
		);
		let mut atom = &data[..size];
		if let Err(err) = <mp4_atom::Any as mp4_atom::Decode>::decode(&mut atom) {
			panic!(
				"an exported {} box does not decode: {err}",
				String::from_utf8_lossy(&header[4..8])
			);
		}
		data = &data[size..];
	}
}

/// Assert that `data` is whole EBML elements: only the Segment and its Clusters may leave their
/// size unknown, since they stream, and every element inside them is whole.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn check_elements(mut data: &[u8]) {
	const SEGMENT: u64 = 0x18538067;
	const CLUSTER: u64 = 0x1f43b675;
	while !data.is_empty() {
		// Matroska writes IDs with their length marker kept.
		let (id, _) = vint(&mut data).unwrap_or_else(|| panic!("an exported element ID is cut short"));
		let (size, width) = vint(&mut data).unwrap_or_else(|| panic!("an exported element size is cut short"));
		let size = size & (u64::MAX >> (64 - 7 * width));
		// An all-ones size is EBML's unknown size.
		if size == (1 << (7 * width)) - 1 {
			assert!(
				matches!(id, SEGMENT | CLUSTER),
				"an exported element {id:#x} has an unknown size"
			);
			continue;
		}
		let size = usize::try_from(size).expect("an element size fits in memory");
		data.split_off(..size).unwrap_or_else(|| {
			panic!(
				"an exported element {id:#x} of {size} bytes overruns the {} left",
				data.len()
			)
		});
	}
}

/// Split an EBML variable-length integer off `data`, returning its bytes, marker included, and
/// its width.
fn vint(data: &mut &[u8]) -> Option<(u64, u32)> {
	let width = data.first()?.leading_zeros() + 1;
	assert!(width <= 8, "an exported element has a zero length marker");
	let bytes = data.split_off(..width as usize)?;
	Some((bytes.iter().fold(0, |acc, &b| acc << 8 | u64::from(b)), width))
}

/// Assert that `data` is an FLV header then whole tags, each followed by its own size.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn check_tags(data: &[u8]) {
	if data.is_empty() {
		return;
	}
	assert!(data.starts_with(b"FLV"), "the export does not start with an FLV header");
	let offset = u32::from_be_bytes(data[5..9].try_into().expect("an FLV header is 9 bytes")) as usize;
	let mut data = &data[offset..];
	let previous = data.split_off(..4).expect("the header is followed by PreviousTagSize0");
	assert_eq!(previous, [0; 4], "PreviousTagSize0 is not zero");
	while !data.is_empty() {
		let header = data
			.split_off(..11)
			.unwrap_or_else(|| panic!("an exported tag header is cut short"));
		let size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
		assert!(
			matches!(header[0], 8 | 9 | 18),
			"an exported tag has type {}",
			header[0]
		);
		data.split_off(..size)
			.unwrap_or_else(|| panic!("an exported tag of {size} bytes overruns the {} left", data.len()));
		let trailer = data
			.split_off(..4)
			.unwrap_or_else(|| panic!("an exported tag is missing its PreviousTagSize"));
		assert_eq!(
			u32::from_be_bytes(trailer.try_into().unwrap()) as usize,
			11 + size,
			"an exported tag's PreviousTagSize does not match it"
		);
	}
}

/// Seeds for [`mux_export`]: catalogs and frames like those the importers publish, through every
/// exporter.
pub(super) fn seeds() -> Vec<super::Seed> {
	let mut seeds = Vec::new();
	for broadcast in broadcasts() {
		for &selector in broadcast.selectors {
			let mut data = vec![selector];
			let len = u16::try_from(broadcast.catalog.len()).expect("a seed catalog fits a u16 length");
			data.extend_from_slice(&len.to_be_bytes());
			data.extend_from_slice(&broadcast.catalog);
			for frame in &broadcast.frames {
				frame.encode(&mut data);
			}
			seeds.push(super::Seed {
				target: "mux_export",
				data,
			});
		}
	}
	seeds
}

/// A seed broadcast: its catalog and the frames written to it.
struct Broadcast {
	/// The selectors of the exporters that take it.
	selectors: &'static [u8],
	catalog: Vec<u8>,
	frames: Vec<Written>,
}

/// A frame a seed writes, encoded as a [`Record`].
struct Written {
	track: u8,
	flags: u8,
	micros: u32,
	payload: Vec<u8>,
}

impl Written {
	/// A Legacy frame: the varint timestamp, then `payload`.
	fn legacy(track: u8, flags: u8, micros: u32, payload: &[u8]) -> Self {
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp: moq_net::Timestamp::from_micros(micros.into()).expect("a seed time"),
			payload: Bytes::copy_from_slice(payload),
		}
		.encode(&mut buf)
		.expect("a seed frame encodes");
		Self {
			track,
			flags,
			micros,
			payload: buf.to_vec(),
		}
	}

	fn encode(&self, out: &mut Vec<u8>) {
		out.extend_from_slice(&[self.track, self.flags]);
		out.extend_from_slice(&self.micros.to_be_bytes());
		let len = u16::try_from(self.payload.len()).expect("a seed payload fits a u16 length");
		out.extend_from_slice(&len.to_be_bytes());
		out.extend_from_slice(&self.payload);
	}
}

/// A catalog of `video` and `audio` renditions, as JSON.
fn catalog(video: Option<hang::catalog::VideoConfig>, audio: Option<hang::catalog::AudioConfig>) -> Vec<u8> {
	let mut catalog = hang::Catalog::<()>::default();
	if let Some(video) = video {
		catalog.video.renditions.insert("video".into(), video);
	}
	if let Some(audio) = audio {
		catalog.audio.renditions.insert("audio".into(), audio);
	}
	catalog.to_json().expect("a seed catalog serializes").into_bytes()
}

/// H.264 with an `avcC` and AAC, as RTMP and fMP4 ingest publish them; in-band H.264, as SRT and
/// Annex-B ingest do; and CMAF passthrough renditions.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn broadcasts() -> Vec<Broadcast> {
	use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};

	let mp4_atom::Codec::Avc1(avc1) = super::codec(include_bytes!("../container/fmp4/test_data/bbb.mp4")) else {
		panic!("bbb.mp4 opens with its H.264 track");
	};
	let (sps, pps) = (
		Bytes::copy_from_slice(&avc1.avcc.sequence_parameter_sets[0]),
		Bytes::copy_from_slice(&avc1.avcc.picture_parameter_sets[0]),
	);
	let avcc = crate::codec::h264::build_avcc(&[sps], &[pps]).expect("bbb's parameter sets build an avcC");

	let h264 = |in_band| H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band,
	};
	let mut video = VideoConfig::new(h264(false));
	video.container = Container::Legacy;
	video.description = Some(avcc);
	video.coded_width = Some(320);
	video.coded_height = Some(240);
	let mut audio = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
	audio.container = Container::Legacy;
	audio.description = Some(Bytes::from_static(&[0x11, 0x90]));
	let mut avc3 = VideoConfig::new(h264(true));
	avc3.container = Container::Legacy;

	// Length-prefixed access units: an IDR slice, then a non-IDR one.
	let idr = [0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let inter = [0, 0, 0, 4, 0x41, 0xe0, 0x12, 0x34];
	let (group, advance) = (Record::NEW_GROUP, Record::ADVANCE);
	// Every exporter, live and recording.
	let all = &[0, 1, 2, 3, 4, 5, 6, 7];
	let av = Broadcast {
		selectors: all,
		catalog: catalog(Some(video), Some(audio)),
		frames: vec![
			Written::legacy(0, group, 0, &idr),
			Written::legacy(1, group, 0, &[0xde, 0xad]),
			Written::legacy(0, advance, 33_333, &inter),
			Written::legacy(1, advance, 21_333, &[0xbe, 0xef]),
			Written::legacy(0, group | advance, 66_666, &idr),
			Written::legacy(1, group | Record::FINISH, 42_666, &[0xca, 0xfe]),
		],
	};

	let annexb = super::h264_stream();
	let in_band = Broadcast {
		selectors: all,
		catalog: catalog(Some(avc3), None),
		frames: vec![
			Written::legacy(0, group, 0, &annexb),
			Written::legacy(0, group | advance, 33_333, &annexb),
		],
	};

	[av, in_band, cmaf()].into()
}

/// bbb.mp4's fragments, passed through as the CMAF renditions its import publishes. Only fMP4
/// passes CMAF through.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn cmaf() -> Broadcast {
	use mp4_atom::DecodeMaybe;

	let catalog = super::imported(true);
	let json = catalog.to_json().expect("a seed catalog serializes").into_bytes();
	// Each rendition's track id, in the order [`tracks`] lists them.
	let init = |container: &hang::catalog::Container| {
		let hang::catalog::Container::Cmaf { init } = container else {
			panic!("a passthrough import publishes CMAF");
		};
		super::moov(init).trak[0].tkhd.track_id
	};
	let video = catalog.video.renditions.values().map(|config| init(&config.container));
	let audio = catalog.audio.renditions.values().map(|config| init(&config.container));
	let ids: Vec<u32> = video.chain(audio).collect();

	let bbb = &include_bytes!("../container/fmp4/test_data/bbb.mp4")[..2035];
	let mut cursor = std::io::Cursor::new(bbb);
	let mut fragment = None;
	let mut frames = Vec::new();
	let mut opened = std::collections::HashSet::new();
	loop {
		let start = cursor.position() as usize;
		let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("bbb.mp4 parses") else {
			break;
		};
		match atom {
			mp4_atom::Any::Moof(moof) => fragment = Some((start, moof)),
			mp4_atom::Any::Mdat(_) => {
				let (start, moof) = fragment.take().expect("bbb.mp4 opens each mdat with a moof");
				let traf = &moof.traf[0];
				let track = ids
					.iter()
					.position(|&id| id == traf.tfhd.track_id)
					.expect("each fragment is a rendition's");
				// Close enough to the media time for a seed: the timescale is the track's own.
				let decode = traf.tfdt.as_ref().map_or(0, |tfdt| tfdt.base_media_decode_time);
				let mut flags = Record::ADVANCE;
				if opened.insert(track) {
					flags |= Record::NEW_GROUP;
				}
				frames.push(Written {
					track: track as u8,
					flags,
					micros: u32::try_from(decode).unwrap_or(u32::MAX),
					payload: bbb[start..cursor.position() as usize].to_vec(),
				});
			}
			_ => {}
		}
	}

	Broadcast {
		selectors: &[0, 4],
		catalog: json,
		frames,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const FREE: [u8; 8] = [0, 0, 0, 8, b'f', b'r', b'e', b'e'];

	/// An FLV header, then one two-byte video tag whose trailer says `previous`.
	fn flv(previous: u8) -> Vec<u8> {
		let mut flv = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
		flv.extend_from_slice(&[9, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0x17, 0x00, 0, 0, 0, previous]);
		flv
	}

	#[test]
	fn whole_framing_passes() {
		check_boxes(&[FREE, FREE].concat());
		check_tags(&flv(13));
		check_elements(&MKV);
	}

	/// An empty EBML header, an unknown-size Segment, then an unknown-size Cluster holding a
	/// Timestamp of 0.
	const MKV: [u8; 25] = [
		0x1A, 0x45, 0xDF, 0xA3, 0x80, // EBML header
		0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // Segment
		0x1F, 0x43, 0xB6, 0x75, 0xFF, 0xE7, 0x81, 0x00, // Cluster
	];

	#[test]
	#[should_panic(expected = "overruns")]
	fn a_cut_cluster_fails() {
		check_elements(&MKV[..MKV.len() - 1]);
	}

	#[test]
	#[should_panic(expected = "unknown size")]
	fn an_unknown_size_timestamp_fails() {
		check_elements(&[&MKV[..23], &[0xFF, 0x00]].concat());
	}

	#[test]
	#[should_panic(expected = "overruns")]
	fn a_cut_box_fails() {
		check_boxes(&[&FREE[..], &[0, 0, 0, 16, b'f', b'r', b'e', b'e']].concat());
	}

	#[test]
	#[should_panic(expected = "does not match")]
	fn a_wrong_tag_size_fails() {
		check_tags(&flv(12));
	}

	#[test]
	#[should_panic(expected = "overruns")]
	fn a_cut_tag_fails() {
		let flv = flv(13);
		check_tags(&flv[..flv.len() - 5]);
	}
}
