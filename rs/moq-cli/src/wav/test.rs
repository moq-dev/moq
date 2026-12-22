use std::io::Cursor;

use super::*;

/// What the writer writes, the reader reads back as 16-bit PCM, sizes filled in.
#[test]
fn round_trips_samples() {
	let mut file = Cursor::new(Vec::new());
	let mut writer = Writer::new(&mut file, 2).unwrap();
	writer.write(&[0.0, 1.0, -1.0, 0.5]).unwrap();
	writer.silence(3).unwrap();
	// Clamped rather than wrapped.
	writer.write(&[2.0, -2.0]).unwrap();
	assert_eq!(writer.frames(), 6);
	writer.finish().unwrap();

	let bytes = file.into_inner();
	assert_eq!(bytes.len(), 44 + 6 * 4);
	assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 24);
	assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 24);

	let mut reader = Reader::new(Cursor::new(bytes)).unwrap();
	assert_eq!(
		reader.header(),
		Header {
			format: moq_audio::Format::S16,
			layout: moq_audio::Layout::Stereo
		}
	);
	let first = reader.next(2).unwrap().unwrap();
	let samples: Vec<i16> = first
		.chunks(2)
		.map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
		.collect();
	assert_eq!(samples, [0, i16::MAX, -i16::MAX, 16384]);
	assert_eq!(reader.next(10).unwrap().unwrap().len(), 4 * 4);
	assert!(reader.next(10).unwrap().is_none());

	reader.rewind().unwrap();
	assert_eq!(reader.next(10).unwrap().unwrap().len(), 6 * 4);
}

fn file(tag: u16, channels: u16, rate: u32, bits: u16, data: &[u8], len: u32) -> Vec<u8> {
	let mut file = b"RIFF\0\0\0\0WAVE".to_vec();
	// An unknown chunk before the format is skipped, padding included.
	file.extend(b"LIST\x03\0\0\0abc\0");
	file.extend(b"fmt \x10\0\0\0");
	file.extend(tag.to_le_bytes());
	file.extend(channels.to_le_bytes());
	file.extend(rate.to_le_bytes());
	file.extend((rate * u32::from(channels) * u32::from(bits) / 8).to_le_bytes());
	file.extend((channels * bits / 8).to_le_bytes());
	file.extend(bits.to_le_bytes());
	file.extend(b"data");
	file.extend(len.to_le_bytes());
	file.extend(data);
	file
}

/// Float input reads as float; a streamed file with no size reads to its end.
#[test]
fn reads_float_and_unsized_data() {
	let data = [0u8; 8 * 3];
	let mut reader = Reader::new(Cursor::new(file(FORMAT_FLOAT, 1, 48_000, 32, &data, UNKNOWN_SIZE))).unwrap();
	assert_eq!(reader.header().format, moq_audio::Format::F32);
	assert_eq!(reader.header().layout, moq_audio::Layout::Mono);
	assert_eq!(reader.next(100).unwrap().unwrap().len(), 24);
	assert!(reader.next(100).unwrap().is_none());
}

/// Anything but 48 kHz mono or stereo 16-bit or float fails at the header, and data cut short
/// of its declared size fails when read.
#[test]
fn refuses_what_it_cannot_read() {
	for wav in [
		file(FORMAT_PCM, 2, 44_100, 16, &[], 0),
		file(FORMAT_PCM, 2, 48_000, 24, &[], 0),
		file(FORMAT_FLOAT, 2, 48_000, 64, &[], 0),
		file(FORMAT_PCM, 6, 48_000, 16, &[], 0),
		file(7, 1, 48_000, 16, &[], 0),
		b"RIFX\0\0\0\0WAVE".to_vec(),
		b"RIFF\0\0\0\0WAVEdata\0\0\0\0".to_vec(),
	] {
		assert!(Reader::new(Cursor::new(wav)).is_err());
	}

	let mut reader = Reader::new(Cursor::new(file(FORMAT_PCM, 1, 48_000, 16, &[0; 4], 8))).unwrap();
	assert!(reader.next(100).is_err());
}
