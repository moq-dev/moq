//! Copies and allocations each media path makes per payload byte: LOC frames, FLV, H.265 and AV1
//! import, MPEG-TS passthrough, and MKV export.
//!
//! Throughput counts payload bytes, so swole's allocated bytes per byte reads as the number of
//! times a path buffers each payload. Every setup reads the path's whole output back first.
//!
//! Run with `cargo bench -p moq-mux --bench media_paths`.
use std::fmt;
use std::io::Cursor;
use std::sync::LazyLock;
use std::time::Duration;

use bytes::Bytes;
use moq_net::Timestamp;
use swole::bench;

/// A clock that stands still, so no deadline fires differently on a slower host.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap()
});

/// Longer than any fixture, so a reader starting after the fact still gets every group.
const RECORDING: Duration = Duration::from_secs(30);

/// Media frames a swept call carries, a keyframe opening every [`GOP`].
const FRAMES: usize = 64;
const GOP: usize = 16;

/// Bytes per media frame: an audio packet or small delta, a delta, and a keyframe.
const SIZES: [usize; 3] = [256, 4096, 65_536];

/// What each call consumes, rebuilt from `from` before the next one.
struct Fresh<F, T> {
	from: F,
	make: fn(&F) -> T,
	next: Option<T>,
}

impl<F, T> Fresh<F, T> {
	fn new(from: F, make: fn(&F) -> T) -> Self {
		Self { from, make, next: None }
	}

	fn take(&mut self) -> (&F, T) {
		(&self.from, self.next.take().expect("refilled before each call"))
	}
}

fn refill<F, T>(fresh: &mut Fresh<F, T>) {
	fresh.next = Some((fresh.make)(&fresh.from));
}

/// A transport chunk size, or the whole input at once.
#[derive(Clone, Copy)]
enum Chunk {
	Bytes(usize),
	Whole,
}

impl Chunk {
	fn size(self, len: usize) -> usize {
		match self {
			Self::Bytes(size) => size,
			Self::Whole => len,
		}
	}
}

impl fmt::Display for Chunk {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self {
			Self::Bytes(size) => write!(f, "{size}"),
			Self::Whole => write!(f, "whole"),
		}
	}
}

/// A broadcast to import into, and its catalog.
struct Target<E: moq_mux::catalog::hang::CatalogExt = ()> {
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer<E>,
}

impl Target {
	fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		Self { broadcast, catalog }
	}

	fn video(&self) -> moq_net::track::Producer {
		self.broadcast
			.create_track("video", self.catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap()
	}

	/// The media frames of the only rendition, each its timestamp in microseconds, whether it opens
	/// a group, and its payload.
	fn read(&self) -> Vec<(u64, bool, Bytes)> {
		let catalog = self.catalog.snapshot();
		let mut names = catalog.video.renditions.keys().chain(catalog.audio.renditions.keys());
		let name = names.next().expect("a rendition");
		assert_eq!(names.next(), None, "one rendition");
		read(&self.broadcast, name)
			.into_iter()
			.map(|(first, frame)| {
				let frame = hang::container::Frame::decode(frame.payload).unwrap();
				(frame.timestamp.as_micros().unwrap() as u64, first, frame.payload)
			})
			.collect()
	}
}

/// Every object of a finished track in order, with whether it is its group's first.
fn read(broadcast: &moq_net::broadcast::Producer, name: &str) -> Vec<(bool, moq_net::frame::Frame)> {
	RUNTIME.block_on(async {
		let range = moq_net::track::Range::from(moq_net::track::Start::Live {
			min: Some(RECORDING),
			max: Some(RECORDING),
		});
		let mut track = broadcast
			.consume()
			.track(name)
			.unwrap()
			.subscribe(moq_net::track::Subscription::default().with_ranges([range]))
			.await
			.unwrap()
			.ordered();
		let mut frames = Vec::new();
		while let Some(mut group) = track.next_group().await.unwrap() {
			let mut first = true;
			while let Some(frame) = group.read_frame().await.unwrap() {
				frames.push((std::mem::take(&mut first), frame));
			}
		}
		frames
	})
}

/// LOC frames across payload size, with and without a per-frame timescale.
mod loc {
	use std::fmt;

	use bytes::Bytes;
	use moq_mux::container::loc::{Frame, decode, encode};
	use swole::bench;

	/// Named `<size>` or `<size>/timescale`.
	#[derive(Clone, Copy)]
	struct Case {
		size: usize,
		timescale: bool,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
			write!(f, "{}{}", self.size, if self.timescale { "/timescale" } else { "" })
		}
	}

	fn cases() -> Vec<Case> {
		super::SIZES
			.into_iter()
			.flat_map(|size| [false, true].map(|timescale| Case { size, timescale }))
			.collect()
	}

	fn frame(case: Case) -> Frame {
		// An hour in, so the timestamp takes the varint width a live stream's does.
		let mut frame = Frame::new(3_600_000_000, Bytes::from(vec![0x5a; case.size]));
		frame.timescale = case.timescale.then_some(moq_net::Timescale::MICRO);
		let decoded = decode(encode(&frame).unwrap()).unwrap();
		assert_eq!(decoded.timestamp, frame.timestamp);
		assert_eq!(decoded.timescale, frame.timescale);
		assert_eq!(decoded.payload, frame.payload);
		frame
	}

	fn encoded(case: Case) -> Bytes {
		encode(&frame(case)).unwrap()
	}

	#[bench(args = cases(), setup = frame, bytes = |case: Case| case.size)]
	fn loc_encode(frame: &Frame) -> Bytes {
		encode(frame).unwrap()
	}

	#[bench(args = cases(), setup = encoded, bytes = |case: Case| case.size)]
	fn loc_decode(encoded: &Bytes) -> Frame {
		decode(encoded.clone()).unwrap()
	}
}

type FlvImporter = (Target, moq_mux::container::flv::Import);
type FlvImported = (Target, moq_mux::container::flv::Finished);

fn flv_importer() -> FlvImporter {
	let target = Target::new();
	let import = moq_mux::container::flv::Import::new(target.broadcast.clone(), target.catalog.reserve());
	(target, import)
}

fn import_flv((target, mut import): FlvImporter, data: &[u8], chunk: usize) -> FlvImported {
	for chunk in data.chunks(chunk) {
		import.decode(chunk).unwrap();
	}
	(target, import.finish().unwrap())
}

/// The tag type, milliseconds, and body of every tag in an FLV file.
fn flv_tags(mut data: &[u8]) -> Vec<(u8, u64, &[u8])> {
	data = &data[13..];
	let mut tags = Vec::new();
	while !data.is_empty() {
		let size = u32::from_be_bytes([0, data[1], data[2], data[3]]) as usize;
		let millis = u32::from_be_bytes([data[7], data[4], data[5], data[6]]);
		tags.push((data[0], millis.into(), &data[11..11 + size]));
		data = &data[11 + size + 4..];
	}
	tags
}

/// An FLV file, its chunk size, and an importer for each call.
type FlvImport = Fresh<(Bytes, usize), FlvImporter>;

/// `data` in `chunk`s, checked to publish the payload of every coded tag after its `header` bytes.
fn flv_importing(data: Bytes, chunk: Chunk, header: usize) -> FlvImport {
	let chunk = chunk.size(data.len());
	let (target, _finished) = import_flv(flv_importer(), &data, chunk);
	let published = target.read();
	let coded: Vec<_> = flv_tags(&data)
		.into_iter()
		.filter(|(kind, _, body)| matches!(kind, 8 | 9) && body[1] == 1)
		.collect();
	assert!(!coded.is_empty());
	assert_eq!(published.len(), coded.len());
	// The first frame anchors the timeline.
	let shift = published[0].0 - coded[0].1 * 1000;
	for ((micros, _, payload), (_, millis, body)) in published.iter().zip(coded) {
		assert_eq!(*micros, millis * 1000 + shift);
		assert_eq!(payload, &body[header..]);
	}
	Fresh::new((data, chunk), |_| flv_importer())
}

/// A captured HE-AAC file.
#[derive(Clone, Copy)]
struct FlvFile {
	name: &'static str,
	data: &'static [u8],
}

impl fmt::Display for FlvFile {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(self.name)
	}
}

const FLV_FILES: [FlvFile; 2] = [
	FlvFile {
		name: "he_aac",
		data: include_bytes!("../src/container/ts/test_data/he_aac.flv"),
	},
	FlvFile {
		name: "he_aac_v2",
		data: include_bytes!("../src/container/ts/test_data/he_aac_v2.flv"),
	},
];

fn flv_file(file: FlvFile) -> FlvImport {
	flv_importing(Bytes::from_static(file.data), Chunk::Whole, 2)
}

/// Real HE-AAC, whose audio frames are small enough for fixed costs to dominate.
#[bench(args = FLV_FILES, setup = flv_file, before = refill, bytes = |file: FlvFile| file.data.len())]
fn flv_audio_import(fresh: &mut FlvImport) -> FlvImported {
	let ((data, chunk), import) = fresh.take();
	import_flv(import, data, *chunk)
}

/// [`FRAMES`] frames of `size` bytes in transport chunks, named `<size>/<chunk>`.
#[derive(Clone, Copy)]
struct Chunked {
	size: usize,
	chunk: Chunk,
}

impl fmt::Display for Chunked {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.size, self.chunk)
	}
}

fn chunked() -> Vec<Chunked> {
	SIZES
		.into_iter()
		.flat_map(|size| [Chunk::Bytes(1500), Chunk::Whole].map(|chunk| Chunked { size, chunk }))
		.collect()
}

// A real baseline SPS, also exercised by the H.264 import regression.
const SPS: &[u8] = &[
	0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00, 0x07, 0xd0, 0x00, 0x01,
	0xd4, 0xc0, 0x80,
];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

/// Length-prefixed H.264 frame `index`, `size` bytes with its prefix.
fn avc_frame(index: usize, size: usize) -> Vec<u8> {
	let mut frame = vec![0xff; size];
	frame[..4].copy_from_slice(&(size as u32 - 4).to_be_bytes());
	frame[4] = if index.is_multiple_of(GOP) { 0x65 } else { 0x41 };
	// Tells one frame from another when the output is compared.
	frame[5] = 0x80 | index as u8;
	frame
}

/// [`FRAMES`] H.264 frames of `size` bytes at 50 fps, as RTMP publishers and FFmpeg mux them.
fn flv_video(size: usize) -> Bytes {
	let mut avcc = vec![1, 0x42, 0xc0, 0x1f, 0xff, 0xe1];
	avcc.extend((SPS.len() as u16).to_be_bytes());
	avcc.extend(SPS);
	avcc.extend([1, 0, PPS.len() as u8]);
	avcc.extend(PPS);

	let mut out = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
	let mut tag = |millis: u32, header: [u8; 5], data: &[u8]| {
		let size = (header.len() + data.len()) as u32;
		out.push(9);
		out.extend(&size.to_be_bytes()[1..]);
		out.extend(&millis.to_be_bytes()[1..]);
		out.extend([(millis >> 24) as u8, 0, 0, 0]);
		out.extend(header);
		out.extend(data);
		out.extend((11 + size).to_be_bytes());
	};
	tag(0, [0x17, 0, 0, 0, 0], &avcc);
	for index in 0..FRAMES {
		let kind = if index.is_multiple_of(GOP) { 0x17 } else { 0x27 };
		tag(index as u32 * 20, [kind, 1, 0, 0, 0], &avc_frame(index, size));
	}
	out.into()
}

fn flv_chunked(case: Chunked) -> FlvImport {
	flv_importing(flv_video(case.size), case.chunk, 5)
}

/// H.264 video tags across frame and transport chunk sizes.
#[bench(args = chunked(), setup = flv_chunked, before = refill, bytes = |case: Chunked| case.size * FRAMES)]
fn flv_video_import(fresh: &mut FlvImport) -> FlvImported {
	let ((data, chunk), import) = fresh.take();
	import_flv(import, data, *chunk)
}

/// An access unit's size: as encoded, or padded to a byte count.
#[derive(Clone, Copy)]
enum Unit {
	Encoded,
	Padded(usize),
}

impl fmt::Display for Unit {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self {
			Self::Encoded => write!(f, "encoded"),
			Self::Padded(size) => write!(f, "{size}"),
		}
	}
}

fn units() -> Vec<Unit> {
	std::iter::once(Unit::Encoded)
		.chain(SIZES[1..].iter().copied().map(Unit::Padded))
		.collect()
}

/// Access units in decode order, each with its presentation time.
type Units = Vec<(Timestamp, Bytes)>;

fn units_len(units: &Units) -> usize {
	units.iter().map(|(_, unit)| unit.len()).sum()
}

/// A finished codec import, returned so the measured call drops none of it.
type CodecImported = (
	Target,
	moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>,
);

mod h265_path {
	use moq_mux::codec::h265::{Import, Split};
	use mpeg2ts::pes::{PesPacketReader, ReadPesPacket};
	use mpeg2ts::ts::TsPacketReader;

	use swole::bench;

	use super::*;

	/// Four repeats of the capture's 12 pictures, B pictures included.
	fn stream(unit: Unit) -> Units {
		let capture = include_bytes!("../src/container/ts/test_data/poc-hevc.ts");
		let mut reader = PesPacketReader::new(TsPacketReader::new(Cursor::new(capture)));
		let mut pictures = Vec::new();
		while let Some(pes) = reader.read_pes_packet().unwrap() {
			let mut data = pes.data;
			if let Unit::Padded(size) = unit {
				assert!(data.len() <= size);
				// Nonzero padding extends the final slice without faking a start code.
				data.resize(size, 0xff);
			}
			pictures.push((pes.header.pts.unwrap().as_u64(), Bytes::from(data)));
		}
		assert_eq!(pictures.len(), 12);
		(0..4)
			.flat_map(|repeat| {
				pictures.iter().map(move |(pts, data)| {
					let pts = pts + repeat * 12 * 3600;
					(Timestamp::from_scale(pts, 90_000).unwrap(), data.clone())
				})
			})
			.collect()
	}

	fn len(unit: Unit) -> usize {
		units_len(&stream(unit))
	}

	/// The NAL units between start codes of either length.
	fn nals(annexb: &[u8]) -> Vec<&[u8]> {
		let mut starts: Vec<usize> = (0..annexb.len() - 2)
			.filter(|&at| annexb[at..at + 3] == [0, 0, 1])
			.collect();
		starts.push(annexb.len());
		starts
			.windows(2)
			.map(|pair| {
				let nal = &annexb[pair[0] + 3..pair[1]];
				&nal[..nal.iter().rposition(|&byte| byte != 0).unwrap() + 1]
			})
			.collect()
	}

	type Importer = (Target, Import, Split);

	fn importer(_: &Units) -> Importer {
		let target = Target::new();
		let import = Import::new(target.video(), target.catalog.reserve(), Default::default()).unwrap();
		(target, import, Split::new())
	}

	fn run((target, mut import, mut split): Importer, units: &Units) -> CodecImported {
		for (pts, unit) in units {
			let mut frames = split.decode(unit, *pts).unwrap();
			frames.extend(split.flush(*pts).unwrap());
			import.decode(frames).unwrap();
		}
		(target, import.finish().unwrap())
	}

	fn importing(unit: Unit) -> Fresh<Units, Importer> {
		let units = stream(unit);
		let (target, _finished) = run(importer(&units), &units);
		let published = target.read();
		assert_eq!(published.len(), units.len());
		let first = units[0].0.as_micros().unwrap() as u64;
		for (index, ((micros, key, payload), (pts, unit))) in published.iter().zip(&units).enumerate() {
			assert_eq!(micros - published[0].0, pts.as_micros().unwrap() as u64 - first);
			assert_eq!(*key, index % 12 == 0);
			assert_eq!(nals(payload), nals(unit));
		}
		Fresh::new(units, importer)
	}

	/// Annex-B H.265 from a real encode, split and published.
	#[bench(args = units(), setup = importing, before = refill, bytes = len)]
	fn h265_import(fresh: &mut Fresh<Units, Importer>) -> CodecImported {
		let (units, importer) = fresh.take();
		run(importer, units)
	}
}

mod av1_path {
	use moq_mux::codec::av1::{Import, Split};
	use mp4_atom::DecodeMaybe;

	use swole::bench;

	use super::*;

	/// The low-overhead OBU `payload` of type `kind`.
	fn obu(kind: u8, payload: &[u8]) -> Vec<u8> {
		let mut out = vec![kind << 3 | 2];
		let mut size = payload.len();
		while size >= 0x80 {
			out.push(size as u8 | 0x80);
			size >>= 7;
		}
		out.push(size as u8);
		out.extend(payload);
		out
	}

	/// [`FRAMES`] temporal units of the capture's key frame, all but each [`GOP`]'s first without its
	/// sequence header and marked as inter frames.
	fn stream(unit: Unit) -> Units {
		let mut capture = Cursor::new(include_bytes!("../src/container/fmp4/test_data/av1.mp4").as_slice());
		let sample = loop {
			if let mp4_atom::Any::Mdat(mdat) = mp4_atom::Any::decode_maybe(&mut capture).unwrap().unwrap() {
				break mdat.data;
			}
		};
		// An 11-byte sequence header OBU, then the frame OBU behind its type and two-byte size.
		let (sequence, frame) = sample.split_at(13);
		assert_eq!((sequence[0], sequence[1], frame[0]), (1 << 3 | 2, 11, 6 << 3 | 2));
		let frame = &frame[3..];
		(0..FRAMES)
			.map(|index| {
				let key = index.is_multiple_of(GOP);
				let mut data = obu(2, &[]);
				if key {
					data.extend(sequence);
				}
				let mut frame = frame.to_vec();
				if !key {
					// show_existing_frame 0, frame_type INTER_FRAME, show_frame 1.
					frame[0] = 0x30;
				}
				if let Unit::Padded(size) = unit {
					// Four bytes frame a payload of 128 bytes to 2 MiB; a shorter size needs less.
					let framing = obu(6, &vec![0; size]).len() - size;
					frame.resize(size - data.len() - framing, 0xff);
				}
				data.extend(obu(6, &frame));
				(Timestamp::from_millis(index as u64 * 20).unwrap(), data.into())
			})
			.collect()
	}

	fn len(unit: Unit) -> usize {
		units_len(&stream(unit))
	}

	type Importer = (Target, Import, Split);

	fn importer(_: &Units) -> Importer {
		let target = Target::new();
		let import = Import::new(target.video(), target.catalog.reserve(), Default::default()).unwrap();
		(target, import, Split::new())
	}

	fn run((target, mut import, mut split): Importer, units: &Units) -> CodecImported {
		for (pts, unit) in units {
			let mut frames = split.decode(unit, *pts).unwrap();
			frames.extend(split.flush(*pts).unwrap());
			import.decode(frames).unwrap();
		}
		(target, import.finish().unwrap())
	}

	fn importing(unit: Unit) -> Fresh<Units, Importer> {
		let units = stream(unit);
		let (target, _finished) = run(importer(&units), &units);
		let published = target.read();
		assert_eq!(published.len(), units.len());
		for (index, ((micros, key, payload), (pts, unit))) in published.iter().zip(&units).enumerate() {
			assert_eq!(micros - published[0].0, pts.as_micros().unwrap() as u64);
			assert_eq!(*key, index.is_multiple_of(GOP));
			assert_eq!(payload, unit);
		}
		Fresh::new(units, importer)
	}

	/// AV1 temporal units from a real encode's key frame, split and published.
	#[bench(args = units(), setup = importing, before = refill, bytes = len)]
	fn av1_import(fresh: &mut Fresh<Units, Importer>) -> CodecImported {
		let (units, importer) = fresh.take();
		run(importer, units)
	}
}

mod ts {
	use moq_mux::container::ts::passthrough::Finished;
	use moq_mux::container::ts::{Ext, Passthrough};

	use swole::bench;

	use super::*;

	/// A capture in transport chunks, named `<capture>/<chunk>`.
	#[derive(Clone, Copy)]
	struct Case {
		name: &'static str,
		data: &'static [u8],
		chunk: Chunk,
	}

	impl fmt::Display for Case {
		fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
			write!(f, "{}/{}", self.name, self.chunk)
		}
	}

	fn cases() -> Vec<Case> {
		let captures: [(&'static str, &'static [u8]); 2] = [
			(
				"bbb5s_cbr",
				include_bytes!("../src/container/ts/test_data/bbb5s_cbr.ts"),
			),
			("poc-avc", include_bytes!("../src/container/ts/test_data/poc-avc.ts")),
		];
		captures
			.into_iter()
			.flat_map(|(name, data)| {
				// Seven packets, as UDP and SRT carry them.
				[Chunk::Bytes(1316), Chunk::Whole].map(|chunk| Case { name, data, chunk })
			})
			.collect()
	}

	type Importer = (Target<Ext>, Passthrough);
	type Imported = (Target<Ext>, Finished);

	fn importer(_: &Case) -> Importer {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config =
			moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<Ext>::default());
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		let import = Passthrough::new(broadcast.clone(), catalog.reserve()).unwrap();
		(Target { broadcast, catalog }, import)
	}

	fn run((target, mut import): Importer, case: &Case) -> Imported {
		for chunk in case.data.chunks(case.chunk.size(case.data.len())) {
			import.decode(chunk).unwrap();
		}
		(target, import.finish().unwrap())
	}

	fn importing(case: Case) -> Fresh<Case, Importer> {
		let (target, finished) = run(importer(&case), &case);
		let published: Vec<u8> = read(&target.broadcast, finished.track())
			.into_iter()
			.flat_map(|(_, frame)| frame.payload)
			.collect();
		// Both captures open with an SDT, PAT and PMT, then the random access point the first
		// group starts at.
		assert!(published == case.data[3 * 188..], "packets were lost or changed");
		Fresh::new(case, importer)
	}

	/// A capture carried whole, its packets regrouped into objects.
	#[bench(args = cases(), setup = importing, before = refill, bytes = |case: Case| case.data.len())]
	fn ts_passthrough(fresh: &mut Fresh<Case, Importer>) -> Imported {
		let (case, importer) = fresh.take();
		run(importer, case)
	}
}

mod mkv {
	use moq_mux::catalog::{CatalogFormat, Consumer};
	use moq_mux::container::{Delay, mkv};
	use webm_iterable::WebmIterator;
	use webm_iterable::matroska_spec::{Block, MatroskaSpec, SimpleBlock};

	use swole::bench;

	use super::*;

	/// What a cluster holds.
	#[derive(Clone, Copy)]
	enum Cluster {
		Frame,
		Group,
	}

	impl fmt::Display for Cluster {
		fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
			f.write_str(match self {
				Self::Frame => "frame",
				Self::Group => "group",
			})
		}
	}

	const OPUS: &[u8] = include_bytes!("../src/container/mkv/test_data/opus.webm");

	/// What keeps an exported broadcast served, dropped outside the measurement.
	struct Served {
		_imported: Box<dyn std::any::Any>,
		_origin: moq_net::origin::Producer,
		driver: tokio::task::JoinHandle<moq_net::Error>,
	}

	impl Drop for Served {
		fn drop(&mut self) {
			self.driver.abort();
		}
	}

	type Exporter = (mkv::Export<Consumer>, Served);

	/// An export of what `import` publishes, opened.
	fn open(
		cluster: Cluster,
		import: impl FnOnce(moq_net::broadcast::Producer, moq_mux::catalog::Reserved) -> Box<dyn std::any::Any>,
	) -> Exporter {
		RUNTIME.block_on(async {
			let (origin, driver) = moq_net::origin::Producer::new(Default::default());
			let driver = tokio::spawn(moq_net::clock::run(driver));
			let route = origin.route("bench", moq_net::origin::RouteOptions::hidden()).unwrap();
			let broadcast = route.broadcast().clone();
			let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.clone(), Default::default()).unwrap();
			let imported = import(broadcast, catalog.reserve());
			catalog.finish().unwrap();
			route.announce().unwrap();
			let resolved = origin.consume().request("bench", None).await.unwrap();
			let source = moq_mux::Source::new(origin.consume(), resolved);
			let stream = source.catalog::<()>(CatalogFormat::Hang).await.unwrap();
			let mut export = mkv::Export::new(source, stream).with_delay(Delay::default().with_max(RECORDING));
			if let Cluster::Frame = cluster {
				export = export.with_fragment_duration(Duration::ZERO);
			}
			let served = Served {
				_imported: Box::new((route, catalog, imported)),
				_origin: origin,
				driver,
			};
			(export, served)
		})
	}

	fn opus_exporter(cluster: &Cluster) -> Exporter {
		open(*cluster, |broadcast, reserved| {
			let mut import = mkv::Import::new(broadcast, reserved);
			import.decode(OPUS).unwrap();
			Box::new(import.finish().unwrap())
		})
	}

	fn video_exporter((case, data): &(Video, Bytes)) -> Exporter {
		open(case.cluster, |broadcast, reserved| {
			let mut import = moq_mux::container::flv::Import::new(broadcast, reserved);
			import.decode(data).unwrap();
			Box::new(import.finish().unwrap())
		})
	}

	fn drain((mut export, served): Exporter, mut chunk: impl FnMut(Bytes)) -> Served {
		RUNTIME.block_on(async {
			while let Some(next) = export.next().await.unwrap() {
				chunk(next);
			}
		});
		served
	}

	/// The payload of every block in a file, whether simple or in a group.
	fn blocks(file: &[u8]) -> Vec<Vec<u8>> {
		WebmIterator::new(Cursor::new(file), &[])
			.filter_map(|tag| {
				let tag = tag.unwrap();
				match &tag {
					MatroskaSpec::SimpleBlock(_) => {
						Some(SimpleBlock::try_from(&tag).unwrap().raw_frame_data().to_vec())
					}
					MatroskaSpec::Block(_) => Some(Block::try_from(&tag).unwrap().raw_frame_data().to_vec()),
					_ => None,
				}
			})
			.collect()
	}

	/// Check an export carries `expected`, a cluster per frame or per group.
	fn check(exporter: Exporter, cluster: Cluster, expected: Vec<Vec<u8>>) {
		let mut chunks = Vec::new();
		drain(exporter, |chunk| chunks.push(chunk));
		if let Cluster::Frame = cluster {
			assert_eq!(chunks.len(), 1 + expected.len());
		}
		assert!(
			blocks(&chunks.concat()) == expected,
			"the export lost or changed a block"
		);
	}

	fn opus(cluster: Cluster) -> Fresh<Cluster, Exporter> {
		let expected = blocks(OPUS);
		assert!(!expected.is_empty());
		check(opus_exporter(&cluster), cluster, expected);
		Fresh::new(cluster, opus_exporter)
	}

	fn opus_len(_: Cluster) -> usize {
		blocks(OPUS).iter().map(Vec::len).sum()
	}

	/// Real Opus packets, whose payloads are small enough for block and cluster headers to show.
	#[bench(args = [Cluster::Frame, Cluster::Group], setup = opus, before = refill, bytes = opus_len)]
	fn mkv_audio_export(fresh: &mut Fresh<Cluster, Exporter>) -> Served {
		let (_, exporter) = fresh.take();
		drain(exporter, |chunk| drop(std::hint::black_box(chunk)))
	}

	/// [`FRAMES`] H.264 frames of `size` bytes, named `<size>/<cluster>`.
	#[derive(Clone, Copy)]
	struct Video {
		size: usize,
		cluster: Cluster,
	}

	impl fmt::Display for Video {
		fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
			write!(f, "{}/{}", self.size, self.cluster)
		}
	}

	fn videos() -> Vec<Video> {
		SIZES
			.into_iter()
			.flat_map(|size| [Cluster::Frame, Cluster::Group].map(|cluster| Video { size, cluster }))
			.collect()
	}

	type VideoExport = Fresh<(Video, Bytes), Exporter>;

	fn video(case: Video) -> VideoExport {
		let from = (case, flv_video(case.size));
		let expected = (0..FRAMES).map(|index| avc_frame(index, case.size)).collect();
		check(video_exporter(&from), case.cluster, expected);
		Fresh::new(from, video_exporter)
	}

	/// H.264 across frame size, a cluster per frame as a live viewer takes them or per group.
	#[bench(args = videos(), setup = video, before = refill, bytes = |case: Video| case.size * FRAMES)]
	fn mkv_video_export(fresh: &mut VideoExport) -> Served {
		let (_, exporter) = fresh.take();
		drain(exporter, |chunk| drop(std::hint::black_box(chunk)))
	}
}

/// Pin glibc's heap, as the `ts_schedule` bench does: these calls free megabytes, near where glibc
/// trims the heap's top, so whether each call faults its pages in again otherwise follows the
/// process's heap history rather than the path.
fn hold_heap() {
	#[cfg(all(target_os = "linux", target_env = "gnu"))]
	// SAFETY: mallopt only tunes the allocator, called before anything is measured.
	unsafe {
		assert_eq!(libc::mallopt(libc::M_MMAP_THRESHOLD, 32 << 20), 1);
		assert_eq!(libc::mallopt(libc::M_TRIM_THRESHOLD, libc::c_int::MAX), 1);
	}
}

fn main() {
	hold_heap();
	swole::main();
}
