use std::io::Cursor;

use super::*;

fn picture(size: moq_video::Size, fill: u8) -> moq_video::I420 {
	let header = Header {
		size,
		framerate: moq_video::FrameRate::new(30, 1).unwrap(),
	};
	moq_video::I420::new(size, vec![fill; header.frame_len()]).unwrap()
}

/// What the writer writes, the reader reads back: header, every picture, and the end.
#[test]
fn round_trips_pictures() {
	let size = moq_video::Size::new(4, 2);
	let rate = moq_video::FrameRate::new(30000, 1001).unwrap();
	let mut out = Vec::new();
	let mut writer = Writer::new(&mut out, rate);
	for fill in [1, 2, 3] {
		writer.write(&picture(size, fill)).unwrap();
	}
	assert_eq!(writer.frames(), 3);
	writer.finish().unwrap();
	assert!(out.starts_with(b"YUV4MPEG2 W4 H2 F30000:1001 Ip A1:1 C420jpeg\nFRAME\n"));

	let mut reader = Reader::new(Cursor::new(out)).unwrap();
	assert_eq!(reader.header(), Header { size, framerate: rate });
	for fill in [1, 2, 3] {
		assert_eq!(reader.next().unwrap().unwrap().data(), picture(size, fill).data());
	}
	assert!(reader.next().unwrap().is_none());

	// A loop starts over at the first picture.
	reader.rewind().unwrap();
	assert_eq!(reader.next().unwrap().unwrap().data(), picture(size, 1).data());
}

/// One file holds one size, so a second one fails rather than corrupting the stream.
#[test]
fn refuses_a_size_change() {
	let mut writer = Writer::new(Vec::new(), moq_video::FrameRate::new(30, 1).unwrap());
	writer.write(&picture(moq_video::Size::new(4, 2), 0)).unwrap();
	assert!(writer.write(&picture(moq_video::Size::new(2, 2), 0)).is_err());
}

/// Headers this reader cannot decode correctly fail up front.
#[test]
fn refuses_unsupported_headers() {
	for header in [
		"YUV4MPEG W4 H2 F30:1\n",
		"YUV4MPEG2 W4 H2 F30:1 C444\n",
		"YUV4MPEG2 W4 H2 F30:1 C420p10\n",
		"YUV4MPEG2 W4 H2 F30:1 It\n",
		"YUV4MPEG2 W5 H2 F30:1\n",
		"YUV4MPEG2 W4 H2\n",
		"YUV4MPEG2 H2 F30:1\n",
		"YUV4MPEG2 W4 H2 F30:0\n",
		"YUV4MPEG2 W4 H2 F30:1 Q1\n",
		"YUV4MPEG2 W4 H2 F30:1 é\n",
		"YUV4MPEG2 W99999 H2 F30:1\n",
		"YUV4MPEG2 W4 H2 F30:1",
	] {
		assert!(
			Reader::new(Cursor::new(header.as_bytes().to_vec())).is_err(),
			"{header}"
		);
	}
}

/// A frame cut short is an error, not a silent end.
#[test]
fn refuses_a_truncated_frame() {
	let mut file = b"YUV4MPEG2 W4 H2 F30:1\nFRAME\n".to_vec();
	file.extend([0; 5]);
	let mut reader = Reader::new(Cursor::new(file)).unwrap();
	assert!(reader.next().is_err());

	let file = b"YUV4MPEG2 W4 H2 F30:1\nFRAMX\n".to_vec();
	let mut reader = Reader::new(Cursor::new(file)).unwrap();
	assert!(reader.next().is_err());
}
