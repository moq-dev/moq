use std::time::Duration;

use bytes::Bytes;
use hang::catalog::Container;
use mp4_atom::{Decode, Encode, Matrix, Tkhd};

use super::*;
use crate::container::test_util::{Live, raw_frame, video_frame};
use crate::container::{Delay, flv, fmp4, isobmff, mkv, mp4, ts};

const ONE: i32 = 1 << 16;

/// Each rotation in clockwise degrees, with the `tkhd` matrix `[a, b, c, d]` and the
/// `ProjectionPoseRoll` ffmpeg 9.0.2 writes for it.
const FFMPEG: [(f64, [i32; 4], f64); 4] = [
	(0.0, [ONE, 0, 0, ONE], 0.0),
	(90.0, [0, ONE, -ONE, 0], -90.0),
	(180.0, [-ONE, 0, 0, -ONE], 180.0),
	(270.0, [0, -ONE, ONE, 0], 90.0),
];

fn matrix([a, b, c, d]: [i32; 4]) -> Matrix {
	Matrix {
		a,
		b,
		c,
		d,
		..Default::default()
	}
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
	Mp4,
	Fmp4,
	Cmaf,
	Mkv,
}

impl Format {
	/// Every format a file is written in. `Cmaf` only imports an fMP4 another way.
	const FILES: [Self; 3] = [Self::Mp4, Self::Fmp4, Self::Mkv];

	/// The file ffmpeg wrote, turned to `matrix` or `roll`.
	fn fixture(self, matrix: [i32; 4], roll: f64) -> Vec<u8> {
		let mut data = match self {
			Self::Mp4 => include_bytes!("test_data/rotated.mp4").to_vec(),
			Self::Fmp4 | Self::Cmaf => include_bytes!("test_data/rotated.frag.mp4").to_vec(),
			Self::Mkv => include_bytes!("test_data/rotated.mkv").to_vec(),
		};
		match self {
			Self::Mkv => {
				// The element ID, then its 8-byte size.
				let at = find(&data, &[0x76, 0x75, 0x88]) + 3;
				assert_eq!(data[at..at + 8], (-90f64).to_be_bytes());
				data[at..at + 8].copy_from_slice(&roll.to_be_bytes());
			}
			_ => write_matrix(&mut data, 0, matrix),
		}
		data
	}
}

fn find(data: &[u8], bytes: &[u8]) -> usize {
	data.windows(bytes.len()).position(|window| window == bytes).unwrap()
}

/// Overwrite the matrix of the first `tkhd` at or after `from`, a version 0 one.
fn write_matrix(data: &mut [u8], from: usize, [a, b, c, d]: [i32; 4]) {
	let at = from + find(&data[from..], b"tkhd") + 4 + 40;
	for (index, value) in [(0, a), (1, b), (3, c), (4, d)] {
		data[at + index * 4..][..4].copy_from_slice(&value.to_be_bytes());
	}
}

/// A broadcast a file was imported into.
struct Imported {
	consumer: moq_net::broadcast::Consumer,
	catalog: crate::catalog::Producer,
	_import: Box<dyn std::any::Any>,
}

fn import(format: Format, data: &[u8]) -> crate::Result<Imported> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let reserved = catalog.reserve();
	let import: Box<dyn std::any::Any> = match format {
		Format::Mp4 => {
			let mut import = mp4::Import::new(broadcast, reserved);
			import.decode(data)?;
			Box::new(import.finish()?)
		}
		Format::Fmp4 | Format::Cmaf => {
			let mut import = fmp4::Import::new(broadcast, reserved).with_cmaf(format == Format::Cmaf);
			import.decode(data)?;
			Box::new(import.finish()?)
		}
		Format::Mkv => {
			let mut import = mkv::Import::new(broadcast, reserved);
			import.decode(data)?;
			Box::new(import.finish()?)
		}
	};
	Ok(Imported {
		consumer,
		catalog,
		_import: import,
	})
}

fn rotation(format: Format, data: &[u8]) -> Option<f64> {
	import(format, data).unwrap().catalog.snapshot().video.rotation
}

/// Everything an export of `$export` writes without waiting for more input.
macro_rules! drain {
	($export:expr) => {{
		let mut file = Vec::new();
		while let Ok(next) = kio::clock::timeout(Duration::from_millis(1), $export.next()).await {
			let Some(chunk) = next.expect("the export failed") else {
				break;
			};
			file.extend_from_slice(chunk.as_ref());
		}
		file
	}};
}

/// Export `consumer`'s broadcast as a whole `format` file.
async fn export(format: Format, consumer: &moq_net::broadcast::Consumer) -> Vec<u8> {
	let source = crate::source::announced(consumer).await;
	let catalog = source.catalog::<()>(Default::default()).await.unwrap();
	let delay = Delay::default().with_max(Duration::from_secs(30));
	match format {
		Format::Mp4 => {
			let mut export = mp4::Export::new(source, catalog).with_delay(delay);
			let mut file = drain!(export);
			export.finish(&[]).unwrap().unwrap().write_to(&mut file).unwrap();
			file
		}
		Format::Fmp4 | Format::Cmaf => {
			let mut export = fmp4::Export::new(source, catalog).with_delay(delay);
			drain!(export)
		}
		Format::Mkv => {
			let mut export = mkv::Export::new(source, catalog).with_delay(delay);
			drain!(export)
		}
	}
}

fn tkhd(data: &[u8]) -> Tkhd {
	Tkhd::decode(&mut &data[find(data, b"tkhd") - 4..]).unwrap()
}

#[test]
fn a_matrix_reads_as_the_nearest_quarter_turn() {
	let turned = |degrees: f64, scale: f64| {
		let (sin, cos) = degrees.to_radians().sin_cos();
		[cos, sin, -sin, cos].map(|v| (v * scale * f64::from(ONE)) as i32)
	};
	for (degrees, expected) in [
		(0.0, Rotation::None),
		(44.0, Rotation::None),
		(46.0, Rotation::Quarter),
		(90.0, Rotation::Quarter),
		(134.0, Rotation::Quarter),
		(136.0, Rotation::Half),
		(200.0, Rotation::Half),
		(260.0, Rotation::ThreeQuarter),
		(314.0, Rotation::ThreeQuarter),
		(-44.0, Rotation::None),
	] {
		for scale in [0.01, 1.0, 1000.0] {
			let [a, b, c, d] = turned(degrees, scale);
			assert_eq!(
				Rotation::from_matrix(&matrix([a, b, c, d])),
				(expected, false),
				"{degrees} {scale}"
			);
			// A horizontal flip after the turn leaves it as it was.
			assert_eq!(
				Rotation::from_matrix(&matrix([-a, b, -c, d])),
				(expected, true),
				"{degrees} {scale}"
			);
		}
	}
	// Unequal scales turn nothing by themselves.
	assert_eq!(
		Rotation::from_matrix(&matrix([3 * ONE, 0, 0, ONE])),
		(Rotation::None, false)
	);
	assert_eq!(
		Rotation::from_matrix(&matrix([0, 3 * ONE, -ONE, 0])),
		(Rotation::Quarter, false)
	);
	// A vertical flip is a half turn, flipped.
	assert_eq!(
		Rotation::from_matrix(&matrix([ONE, 0, 0, -ONE])),
		(Rotation::Half, true)
	);
}

#[test]
fn any_matrix_reads_without_panicking() {
	let values = [i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX];
	for a in values {
		for b in values {
			for c in values {
				for d in values {
					let source = matrix([a, b, c, d]);
					let _ = Rotation::from_matrix(&source);
					let mut tkhd = Tkhd {
						matrix: source,
						width: u16::MAX.into(),
						height: u16::MAX.into(),
						..Default::default()
					};
					Rotation::Quarter.write_matrix(&mut tkhd);
					assert_eq!(Rotation::from_matrix(&tkhd.matrix).0, Rotation::Quarter);
				}
			}
		}
	}
	assert_eq!(Rotation::from_matrix(&matrix([0; 4])), (Rotation::None, false));
}

/// The turned picture starts at the origin, where a player that applies the offsets shows it.
#[test]
fn a_written_matrix_keeps_the_picture_in_view() {
	for (degrees, linear, _) in FFMPEG {
		let mut tkhd = Tkhd {
			width: 640.into(),
			height: 360.into(),
			..Default::default()
		};
		Rotation::from_degrees(degrees).unwrap().write_matrix(&mut tkhd);
		let m = &tkhd.matrix;
		assert_eq!([m.a, m.b, m.c, m.d], linear, "{degrees}");
		let (width, height) = (640 * i64::from(ONE), 360 * i64::from(ONE));
		let corners = [(0, 0), (width, 0), (0, height), (width, height)].map(|(x, y)| {
			let one = i64::from(ONE);
			let [a, b, c, d, tx, ty] = [m.a, m.b, m.c, m.d, m.x, m.y].map(i64::from);
			((a * x + c * y) / one + tx, (b * x + d * y) / one + ty)
		});
		let (shown_width, shown_height) = if degrees % 180.0 == 0.0 {
			(width, height)
		} else {
			(height, width)
		};
		assert_eq!(corners.iter().map(|p| p.0).min(), Some(0), "{degrees}");
		assert_eq!(corners.iter().map(|p| p.1).min(), Some(0), "{degrees}");
		assert_eq!(corners.iter().map(|p| p.0).max(), Some(shown_width), "{degrees}");
		assert_eq!(corners.iter().map(|p| p.1).max(), Some(shown_height), "{degrees}");
	}
}

/// Files ffmpeg turned import with their rotation, and every export states it as ffmpeg does and
/// imports back with it, the shape of the picture's samples included.
#[tokio::test(start_paused = true)]
async fn ffmpeg_rotations_survive_every_container() {
	for (degrees, linear, roll) in FFMPEG {
		let expected = (degrees != 0.0).then_some(degrees);
		for from in [Format::Mp4, Format::Fmp4, Format::Cmaf, Format::Mkv] {
			let imported = import(from, &from.fixture(linear, roll)).unwrap();
			let video = imported.catalog.snapshot().video;
			assert_eq!(video.rotation, expected, "{from:?}");
			for to in Format::FILES {
				// MKV carries no CMAF track.
				if (from, to) == (Format::Cmaf, Format::Mkv) {
					continue;
				}
				let file = export(to, &imported.consumer).await;
				match to {
					Format::Mkv => match expected {
						Some(_) => {
							let at = find(&file, &[0x76, 0x75, 0x88]) + 3;
							assert_eq!(file[at..at + 8], roll.to_be_bytes(), "{from:?}");
						}
						None => assert!(!file.windows(2).any(|id| id == [0x76, 0x70]), "{from:?}: a Projection"),
					},
					_ => {
						let m = tkhd(&file).matrix;
						assert_eq!([m.a, m.b, m.c, m.d], linear, "{from:?} to {to:?}");
					}
				}
				let back = import(to, &file).unwrap().catalog.snapshot().video;
				assert_eq!(back.rotation, expected, "{from:?} to {to:?}: {degrees}");
				if to == Format::Mkv {
					// The display size stays the unturned picture's.
					let config = back.renditions.values().next().unwrap();
					assert_eq!((config.coded_width, config.coded_height), (Some(64), Some(48)));
					assert_eq!(
						(config.display_aspect_width, config.display_aspect_height),
						(Some(16), Some(9))
					);
				}
			}
		}
	}
}

#[test]
fn an_import_snaps_to_quarter_turns() {
	let _clock = crate::clock::mock();
	// 100 degrees clockwise.
	let (sin, cos) = 100f64.to_radians().sin_cos();
	let linear = [cos, sin, -sin, cos].map(|v| (v * f64::from(ONE)) as i32);
	for (format, roll, expected) in [
		(Format::Mp4, 0.0, Some(90.0)),
		(Format::Fmp4, 0.0, Some(90.0)),
		(Format::Mkv, -100.0, Some(90.0)),
		(Format::Mkv, 100.0, Some(270.0)),
		(Format::Mkv, 10.0, None),
		(Format::Mkv, -180.0, Some(180.0)),
	] {
		assert_eq!(
			rotation(format, &format.fixture(linear, roll)),
			expected,
			"{format:?} {roll}"
		);
	}
	import(Format::Mkv, &Format::Mkv.fixture(linear, f64::MAX)).unwrap();
	for roll in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
		let result = import(Format::Mkv, &Format::Mkv.fixture(linear, roll));
		assert!(
			matches!(result.err(), Some(crate::Error::Mkv(mkv::Error::UnsupportedSpatial(_)))),
			"{roll}"
		);
	}
}

/// A mirrored track imports turned the way it is once unmirrored, rather than refused.
#[test]
#[tracing_test::traced_test]
fn a_mirrored_track_imports_upright() {
	let _clock = crate::clock::mock();
	for format in [Format::Mp4, Format::Fmp4] {
		assert_eq!(rotation(format, &format.fixture([-ONE, 0, 0, ONE], 0.0)), None);
		// A quarter turn clockwise, then a horizontal flip.
		assert_eq!(rotation(format, &format.fixture([0, ONE, ONE, 0], 0.0)), Some(90.0));
	}
	assert!(logs_contain("mirrors its picture"));
}

/// A file imported into a catalog replaces the rotation an earlier file declared, while an upright
/// one leaves a rotation the caller set and a file without video leaves any.
#[test]
fn a_later_file_replaces_only_an_earlier_files_rotation() {
	let _clock = crate::clock::mock();
	enum Step {
		File(f64),
		Audio,
		Caller(Option<f64>),
	}
	use Step::*;
	for format in [Format::Mp4, Format::Fmp4, Format::Mkv] {
		for (steps, expected) in [
			(&[File(90.0), File(0.0)][..], None),
			(&[File(90.0), File(180.0)], Some(180.0)),
			(&[File(90.0), File(90.0), File(0.0)], None),
			(&[File(90.0), Audio], Some(90.0)),
			(&[Caller(Some(270.0)), File(0.0)], Some(270.0)),
			(&[Caller(Some(90.0)), File(90.0), File(0.0)], Some(90.0)),
			(&[File(90.0), Caller(Some(180.0)), File(0.0)], Some(180.0)),
			(&[File(90.0), Caller(None), File(0.0)], None),
		] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let mut catalog = crate::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
			for step in steps {
				let (broadcast, reserved) = (broadcast.clone(), catalog.reserve());
				match step {
					Caller(rotation) => catalog.modify(None).unwrap().video.rotation = *rotation,
					Audio => {
						let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
						let trak = fmp4::synthesize_audio_trak(1, 48_000, &config).unwrap();
						let init = fmp4::encode_init(None, vec![trak], Vec::new()).unwrap();
						fmp4::Import::new(broadcast, reserved).decode(&init).unwrap();
					}
					File(degrees) => {
						let (_, linear, roll) = FFMPEG.into_iter().find(|(d, ..)| d == degrees).unwrap();
						let data = format.fixture(linear, roll);
						match format {
							Format::Mp4 => mp4::Import::new(broadcast, reserved).decode(&data).unwrap(),
							Format::Mkv => mkv::Import::new(broadcast, reserved).decode(&data).unwrap(),
							_ => fmp4::Import::new(broadcast, reserved).decode(&data).unwrap(),
						}
					}
				}
			}
			assert_eq!(catalog.snapshot().video.rotation, expected, "{format:?}");
		}
	}
}

/// An init declaring two VP8 tracks with these matrices, the second under `handler`.
fn two_tracks(matrices: [[i32; 4]; 2], handler: &[u8; 4]) -> Bytes {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	(config.coded_width, config.coded_height) = (Some(320), Some(240));
	let mut traks: Vec<_> = (1..=2)
		.zip(matrices)
		.map(|(id, linear)| {
			let mut trak = fmp4::synthesize_video_trak(id, 90_000, &config, None).unwrap();
			trak.tkhd.matrix = matrix(linear);
			trak
		})
		.collect();
	if handler == b"soun" {
		let audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let mut trak = fmp4::synthesize_audio_trak(2, 48_000, &audio).unwrap();
		trak.tkhd.matrix = matrix(matrices[1]);
		traks[1] = trak;
	}
	let trexs = (1..=2)
		.map(|track_id| mp4_atom::Trex {
			track_id,
			default_sample_description_index: 1,
			..Default::default()
		})
		.collect();
	fmp4::encode_init(None, traks, trexs).unwrap()
}

#[test]
fn mp4_tracks_must_share_one_rotation() {
	let _clock = crate::clock::mock();
	let [none, quarter, half, _] = FFMPEG.map(|(_, linear, _)| linear);
	let decode = |format, init: &Bytes, select: Option<crate::select::Broadcast>| {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
		let reserved = catalog.reserve();
		let result = match format {
			Format::Mp4 => mp4::Import::new(broadcast, reserved).decode(init),
			_ => {
				let mut import = fmp4::Import::new(broadcast, reserved);
				if let Some(select) = select {
					import = import.with_select(select);
				}
				import.decode(init)
			}
		};
		result.map(|()| catalog.snapshot().video.rotation)
	};
	for format in [Format::Mp4, Format::Fmp4] {
		for matrices in [[none, quarter], [quarter, none], [quarter, half]] {
			assert!(
				matches!(
					decode(format, &two_tracks(matrices, b"vide"), None),
					Err(crate::Error::Cmaf(isobmff::Error::RotationMismatch))
				),
				"{format:?} {matrices:?}"
			);
		}
		assert_eq!(
			decode(format, &two_tracks([half, half], b"vide"), None).unwrap(),
			Some(180.0)
		);
		// Only the video's matrix counts.
		assert_eq!(
			decode(format, &two_tracks([half, quarter], b"soun"), None).unwrap(),
			Some(180.0)
		);
	}
	// Video that isn't imported neither conflicts nor turns anything.
	let audio = crate::select::Broadcast::default().audio(crate::select::Audio::default());
	let init = two_tracks([half, quarter], b"soun");
	assert_eq!(decode(Format::Fmp4, &init, Some(audio)).unwrap(), None);
}

/// Without a rotation, or with one of zero, every container writes the same bytes, and the
/// catalog's last rotation before the header is the one written.
#[tokio::test(start_paused = true)]
async fn an_export_follows_the_catalog() {
	for format in Format::FILES {
		let mut files = Vec::new();
		for rotations in [&[][..], &[0.0], &[-361.0], &[90.0, 0.0], &[90.0], &[0.0, 450.0]] {
			let mut live = Live::avc3();
			for rotation in rotations {
				live.catalog.modify(None).unwrap().video.rotation = Some(*rotation);
			}
			live.track.write(video_frame(0, true)).unwrap();
			live.track.write(video_frame(33_000, false)).unwrap();
			live.track.finish_in_place().unwrap();
			files.push(export(format, &live.consumer()).await);
		}
		let [none, zero, near, cleared, quarter, snapped] = files.try_into().unwrap();
		assert_eq!(none, zero, "{format:?}");
		assert_eq!(none, near, "{format:?}");
		assert_eq!(none, cleared, "{format:?}");
		assert_ne!(none, quarter, "{format:?}");
		assert_eq!(quarter, snapped, "{format:?}");
		assert_eq!(rotation(format, &none), None);
		assert_eq!(rotation(format, &quarter), Some(90.0));
	}
}

/// The catalog can rotate the video after the export described its track and before the header.
#[tokio::test(start_paused = true)]
async fn a_rotation_before_the_header_is_written() {
	// A 320x240 VP8 keyframe.
	const KEYFRAME: &[u8] = &[0x10, 0, 0, 0x9d, 0x01, 0x2a, 64, 1, 240, 0, 0, 0];
	fn vp8(catalog: &mut crate::catalog::Producer, name: String, size: Option<(u32, u32)>) {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		(config.coded_width, config.coded_height) = size.unzip();
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	}
	for format in Format::FILES {
		let mut live = Live::new(".vp8", |catalog, name| vp8(catalog, name, Some((320, 240))));
		// The header waits for the first keyframe to give this one's size.
		let mut other = live.add_track(".vp8", |catalog, name| vp8(catalog, name, None));
		let source = live.source().await;
		let catalog = live.catalog_stream().await;
		let delay = Delay::default().with_max(Duration::from_secs(30));
		macro_rules! run {
			($export:expr) => {{
				let mut export = $export;
				assert!(drain!(export).is_empty(), "{format:?}");
				live.catalog.modify(None).unwrap().video.rotation = Some(90.0);
				assert!(drain!(export).is_empty(), "{format:?}");
				live.catalog.modify(None).unwrap().video.rotation = Some(180.0);
				live.track.write(raw_frame(0, KEYFRAME, true)).unwrap();
				other.write(raw_frame(0, KEYFRAME, true)).unwrap();
				live.track.finish_in_place().unwrap();
				other.finish_in_place().unwrap();
				let file = drain!(export);
				(export, file)
			}};
		}
		let file = match format {
			Format::Mkv => run!(mkv::Export::new(source, catalog).with_delay(delay)).1,
			Format::Mp4 => {
				let (export, mut file) = run!(mp4::Export::new(source, catalog).with_delay(delay));
				export.finish(&[]).unwrap().unwrap().write_to(&mut file).unwrap();
				file
			}
			_ => run!(fmp4::Export::new(source, catalog).with_delay(delay)).1,
		};
		assert_eq!(rotation(format, &file), Some(180.0), "{format:?}");
	}
}

/// A passed-through init keeps its own matrix, mirroring included, unless the catalog turns the
/// video another way.
#[tokio::test(start_paused = true)]
async fn a_passed_through_matrix_yields_to_the_catalog() {
	let [none, quarter, half, _] = FFMPEG.map(|(_, linear, _)| linear);
	let mirrored = [0, ONE, ONE, 0];
	for (source, rotation, written) in [
		(none, None, none),
		(quarter, None, quarter),
		(quarter, Some(90.0), quarter),
		(quarter, Some(0.0), none),
		(quarter, Some(180.0), half),
		(none, Some(90.0), quarter),
		(mirrored, Some(90.0), mirrored),
		(mirrored, Some(180.0), half),
	] {
		let live = Live::new(".m4s", |catalog, name| {
			let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
			(config.coded_width, config.coded_height) = (Some(320), Some(240));
			let mut trak = fmp4::synthesize_video_trak(1, 90_000, &config, None).unwrap();
			trak.tkhd.matrix = matrix(source);
			config.container = Container::Cmaf {
				init: fmp4::encode_init(None, vec![trak], Vec::new()).unwrap(),
			};
			let mut catalog = catalog.modify(None).unwrap();
			catalog.video.renditions.insert(name, config);
			catalog.video.rotation = rotation;
		});
		let mut export = fmp4::Export::new(live.source().await, live.catalog_stream().await);
		let m = tkhd(&drain!(export)).matrix;
		assert_eq!([m.a, m.b, m.c, m.d], written, "{source:?} {rotation:?}");
	}
}

/// Turning the video after the MKV header neither fails the export nor a move to another track.
#[tokio::test(start_paused = true)]
async fn a_rotated_rendition_still_moves() {
	use crate::container::test_util::{Moving, SPS, marked_frame, marks};

	let mut moving = Moving::new();
	let mut export = mkv::Export::new(moving.source().await, moving.catalog_stream().await);
	let mut out = Vec::new();
	for i in 0..30 {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
		out.extend(drain!(export));
	}
	moving.catalog.modify(None).unwrap().video.rotation = Some(90.0);
	moving.point("b", None, SPS);
	out.extend(drain!(export));
	for i in 30..90 {
		moving.b.write(marked_frame(i, 0xb1)).unwrap();
		out.extend(drain!(export));
	}
	assert!(marks(&out).contains(&0xb1), "the moved track continues");
}

/// MPEG-TS and FLV warn once while the video is rotated, and not for a rotation of zero.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn containers_without_a_rotation_warn() {
	const WARNING: &str = "can't carry the video's rotation";
	let count = |expected: usize| {
		move |lines: &[&str]| match lines.iter().filter(|line| line.contains(WARNING)).count() {
			found if found == expected => Ok(()),
			found => Err(format!("expected {expected} warnings, got {found}")),
		}
	};
	let mut live = Live::avc3();
	let mut flv = flv::Export::new(live.source().await, live.catalog_stream().await);
	let mut ts = ts::Export::new(live.source().await, live.catalog_stream().await, Duration::ZERO);
	for (rotation, warnings) in [
		(Some(0.0), 0),
		(Some(90.0), 2),
		(Some(180.0), 2),
		(None, 2),
		(Some(90.0), 4),
	] {
		live.catalog.modify(None).unwrap().video.rotation = rotation;
		drain!(flv);
		while let Ok(chunk) = kio::clock::timeout(Duration::from_millis(1), ts.next()).await {
			assert!(chunk.unwrap().is_some(), "the broadcast is still live");
		}
		logs_assert(count(warnings));
	}
}

/// The `tkhd` a rotation writes still encodes, whatever the size.
#[test]
fn a_rotated_header_encodes() {
	let mut tkhd = Tkhd {
		width: mp4_atom::FixedPoint::new(1920, 0x8000),
		height: 1080.into(),
		..Default::default()
	};
	Rotation::ThreeQuarter.write_matrix(&mut tkhd);
	assert_eq!(tkhd.matrix.y, 1920 * ONE + 0x8000);
	let mut data = Vec::new();
	tkhd.encode(&mut data).unwrap();
	assert_eq!(Tkhd::decode(&mut data.as_slice()).unwrap(), tkhd);
}
