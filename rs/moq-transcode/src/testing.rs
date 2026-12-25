//! Source media for tests: gray 320x240 H.264 at 30 fps, in groups created by their first frame.

use bytes::{Bytes, BytesMut};
use moq_net::frame::Frame;

/// One frame at 30 fps, in microseconds.
pub(crate) const FRAME: u64 = 33_333;

/// `count` gray frames from index `first`, opening on a keyframe, each at its index in microseconds.
pub(crate) fn frames(first: u64, count: u64) -> Vec<hang::container::Frame> {
	let mut encoder = moq_video::encode::Encoder::new(&{
		let mut config = moq_video::encode::Config::new(320, 240, moq_video::FrameRate::new(30, 1).unwrap());
		config.backend = moq_video::encode::Backend::Software;
		config
	})
	.unwrap();
	encoder.cut().unwrap();
	let gray = vec![0x80u8; 320 * 240 * 4];
	let mut frames = Vec::new();
	let mut drain = |encoder: &mut moq_video::encode::Encoder| {
		while let Some(encoded) = encoder.receive().unwrap() {
			frames.push(hang::container::Frame {
				timestamp: encoded.timestamp,
				payload: encoded.payload,
			});
		}
	};
	for index in first..first + count {
		let surface = moq_video::Surface::rgba(&gray, moq_video::Size::new(320, 240)).unwrap();
		let timestamp = moq_net::Timestamp::from_micros(index * FRAME).unwrap();
		encoder.encode(&moq_video::Frame::new(timestamp, surface)).unwrap();
		drain(&mut encoder);
	}
	encoder.flush().unwrap();
	drain(&mut encoder);
	frames
}

/// The catalog entry of a 30 fps avc3 source at 1 Mbps.
pub(crate) fn picture(width: u32, height: u32) -> hang::catalog::VideoConfig {
	let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	video.coded_width = Some(width);
	video.coded_height = Some(height);
	video.bitrate = Some(1_000_000);
	video.framerate = Some(30.0);
	video
}

/// A rung of `short_side` at `bps`.
pub(crate) fn rung(short_side: u32, bps: u64) -> crate::Rung {
	crate::Rung::new(short_side, moq_net::bandwidth::Rate::from_bps(bps))
}

/// Software codecs, serving a rung of each short side at a bitrate that undercuts [`picture`]'s.
pub(crate) fn software(sides: &[u32]) -> crate::Config {
	let mut config = crate::Config::default();
	config.encoder.backend = moq_video::encode::Backend::Software;
	config.decoder.backend = moq_video::decode::Backend::Software;
	let rungs = sides.iter().map(|side| {
		let bps = match side {
			..=60 => 50_000,
			..=120 => 100_000,
			..=180 => 200_000,
			..=240 => 300_000,
			_ => 900_000,
		};
		rung(*side, bps)
	});
	config.ladder = crate::Ladder::new(rungs).unwrap();
	config
}

/// How the first frame opens its group.
#[derive(Clone, Copy)]
pub(crate) enum Open<'a> {
	/// `create_group` through the track's fill handler, at any start, leaving the starts around
	/// it owed while a handler lives.
	Create(&'a moq_net::track::Requests),
	/// `append_group`, skipping every start since the previous append.
	Append,
}

/// A group on `track` holding `frames`, keyed by the first one's timestamp.
pub(crate) fn media_group(
	track: &moq_net::track::Producer,
	open: Open<'_>,
	frames: Vec<hang::container::Frame>,
) -> moq_net::group::Producer {
	let mut frames = frames.into_iter();
	let first = frames.next().expect("a group needs its first frame");
	let mut buf = BytesMut::new();
	first.encode(&mut buf).unwrap();
	let mut group = match open {
		Open::Create(requests) => requests.create_group(Frame::new(first.timestamp, buf.freeze())),
		Open::Append => track.append_group(Frame::new(first.timestamp, buf.freeze())),
	}
	.unwrap();
	extend(&mut group, frames);
	group
}

/// Write `frames` on after what `group` holds.
pub(crate) fn extend(group: &mut moq_net::group::Producer, frames: impl IntoIterator<Item = hang::container::Frame>) {
	for frame in frames {
		frame.write_to(group).unwrap();
	}
}

/// A group created through `writer` at `start` in `track`'s timescale, holding one empty frame: a stand-in
/// whose media nothing reads.
pub(crate) fn stand_in(
	track: &moq_net::track::Producer,
	writer: &moq_net::track::Requests,
	start: u64,
) -> moq_net::group::Producer {
	let timescale = track.info().timescale.expect("a timed track");
	let timestamp = moq_net::Timestamp::new(start, timescale).unwrap();
	writer.create_group(Frame::new(timestamp, Bytes::new())).unwrap()
}

/// A feed of a 320x240 avc3 source track named `video`, decoded in software, leaving each picture
/// through `latest`.
pub(crate) fn video_feed(
	source: &moq_net::broadcast::Producer,
	latest: Option<crate::decoded::Writer>,
) -> crate::feed::Feed {
	let config = picture(320, 240);
	let decoder = software(&[]).decoder();
	let options = crate::feed::VideoOptions {
		decoder,
		latest,
		decoded: crate::active::Decoded::default(),
	};
	crate::feed::Feed::new(source.consume(), "video".into(), config, options)
}

/// Drive a by-key fill through its first encoded frame, leaving the caller in control of time.
pub(crate) async fn open_fetch<'a, M: crate::rung::Media>(
	rung: &'a crate::rung::Rung<M>,
	track: &moq_net::track::Producer,
	fills: &moq_net::track::Requests,
	limit: &'a tokio::sync::Semaphore,
) -> (
	impl Future<Output = Result<(), crate::Error>> + Unpin + 'a,
	moq_net::group::Consumer,
) {
	let mut request = track.consume().fetch_group(0, None);
	assert!(kio::Task::poll(&mut *request, &kio::Waiter::noop()).is_pending());
	let fill = fills.requested_fill().await.unwrap().unwrap();
	let mut serving = Box::pin(async move { crate::rung::fetch(rung, &fill, 0, limit).await });
	let reader = tokio::select! {
		result = &mut serving => panic!("fetch ended early: {result:?}"),
		reader = async {
			let mut reader = request.await.unwrap();
			assert!(reader.read_frame().await.unwrap().is_some());
			reader
		} => reader,
	};
	(serving, reader)
}
