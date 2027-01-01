//! A source group whose decoder drops a picture never finishes as a whole output group, and one
//! that only opens an open GOP does.

use super::*;
use bytes::Bytes;
use hang::container::Frame;

/// A transcoder of one same-size rung, decoding on `backend`, over a source publishing `first`'s
/// sequence.
struct Transcode {
	source: moq_net::track::Producer,
	rung: moq_net::track::Consumer,
	task: tokio::task::JoinHandle<Result<RunOutcome, Error>>,
	// Dropping either ends the source.
	_broadcast: moq_net::broadcast::Producer,
	_catalog: moq_mux::catalog::Producer,
}

impl Transcode {
	async fn new(backend: &str, first: &Frame) -> Self {
		let mut broadcast = moq_net::broadcast::Info::default().produce();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut video = moq_mux::codec::h264::config(&first.payload).unwrap();
		video.framerate = Some(30.0);
		// Above the rung's, or a same-size rung is not worth offering.
		video.bitrate = Some(1_000_000);
		let side = video.coded_height.unwrap();
		catalog.modify(None).unwrap().video.insert("video", video).unwrap();
		let source = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();

		let mut config = Config::default();
		config.encoder.backend = moq_video::encode::Backend::Software;
		config.decoder.backend = moq_video::decode::Backend::Named(backend.into());
		config.ladder = Ladder::new([Rung::new(side, moq_net::bandwidth::Rate::from_bps(500_000))]).unwrap();
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let task = tokio::spawn(Transcoder::new(broadcast.consume(), output, config).unwrap().run());
		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
		let name = format!("video/{side}p");
		await_timed(&mut catalogs, |c| c.video.renditions.contains_key(&name)).await;
		Self {
			source,
			rung: consumer.track(&name).unwrap(),
			task,
			_broadcast: broadcast,
			_catalog: catalog,
		}
	}

	/// Subscribe to the rung, returning once that has started the live decode.
	async fn live(&self) -> moq_net::track::Ordered {
		let mut demand = self.source.demand();
		let subscriber = self.rung.subscribe(None).await.unwrap().ordered();
		while !demand.wanted_changed().await.unwrap() {}
		subscriber
	}

	/// Fetch the rung's group at frame `first`, and [`read`] it.
	async fn fetch(&self, first: u64) -> (Vec<u64>, bool) {
		match self.rung.fetch_group(first * FRAME, None).await {
			Ok(mut group) => read(&mut group).await,
			// Aborted before this got to look, which leaves nothing to read.
			Err(_) => (Vec::new(), false),
		}
	}
}

impl Drop for Transcode {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Read a rung's group to its end: when its pictures present, in frames, and whether it finished
/// whole.
async fn read(group: &mut moq_net::group::Consumer) -> (Vec<u64>, bool) {
	let mut places = Vec::new();
	loop {
		match group.read_frame().await {
			Ok(Some(frame)) => places.push(place(&Frame::decode(frame.payload).unwrap())),
			Ok(None) => return (places, true),
			Err(_) => return (places, false),
		}
	}
}

fn place(frame: &Frame) -> u64 {
	u64::try_from(frame.timestamp.as_micros().unwrap()).unwrap() / FRAME
}

/// Four pictures from frame `first`, the third cut short.
fn damaged(first: u64) -> Vec<Frame> {
	let mut frames = frames(first, 4);
	let payload = &mut frames[2].payload;
	*payload = payload.slice(..payload.len() / 2);
	frames
}

/// The open-GOP fixture's two groups: an IDR GOP presenting 0 to 12, then one whose non-IDR
/// keyframe presents at 16 with the pictures 14, 13 and 15 leading it.
fn open_gop() -> [Vec<Frame>; 2] {
	use moq_mux::codec::annexb;

	let mut data = Bytes::from_static(include_bytes!(
		"../../../moq-video/src/decode/test_data/open_gop_64x64_pattern_29f.h264"
	));
	let mut iter = annexb::NalIterator::new(&mut data);
	let mut nals: Vec<_> = iter.by_ref().map(|nal| nal.unwrap()).collect();
	nals.extend(iter.flush().unwrap());
	let mut frames: Vec<_> = nals
		.split_inclusive(|nal| matches!(nal[0] & 0x1f, 1 | 5))
		.enumerate()
		.map(|(index, nals)| {
			// Each mini-GOP of four codes its last picture first, then the middle one.
			let place = index.checked_sub(1).map_or(0, |at| at / 4 * 4 + [4, 2, 1, 3][at % 4]);
			Frame {
				timestamp: moq_net::Timestamp::from_micros(place as u64 * FRAME).unwrap(),
				payload: annexb::build_prefix(nals),
			}
		})
		.collect();
	assert_eq!(frames.len(), 29);
	let second = frames.split_off(13);
	[frames, second]
}

/// The backends that drop a damaged delta picture without failing. VideoToolbox fails instead.
const DROPPING: [&str; 1] = ["kodecs-h264"];

#[tokio::test(start_paused = true)]
async fn a_live_group_that_lost_a_picture_is_aborted() {
	for backend in DROPPING {
		let mut pictures = damaged(0);
		let transcode = Transcode::new(backend, &pictures[0]).await;
		let mut live = transcode.live().await;

		// Hold the damage back until the reader has the output group.
		let rest = pictures.split_off(2);
		let mut source = media_group(&transcode.source, Open::Append, pictures);
		let mut output = live.next_group().await.unwrap().unwrap();
		extend(&mut source, rest);
		source.finish().unwrap();
		// How much got out before the abort is a race.
		let (_, whole) = read(&mut output).await;
		assert!(!whole, "{backend} finished a group missing pictures");

		media_group(&transcode.source, Open::Append, frames(4, 4))
			.finish()
			.unwrap();
		let mut output = live.next_group().await.unwrap().unwrap();
		assert_eq!(output.start, 4 * FRAME, "{backend}");
		assert_eq!(read(&mut output).await, (vec![4, 5, 6, 7], true), "{backend}");
	}
}

#[tokio::test(start_paused = true)]
async fn a_fetched_group_that_lost_a_picture_is_aborted() {
	for backend in DROPPING {
		let pictures = damaged(0);
		let transcode = Transcode::new(backend, &pictures[0]).await;
		for pictures in [pictures, frames(4, 4)] {
			media_group(&transcode.source, Open::Append, pictures).finish().unwrap();
		}

		let (_, whole) = transcode.fetch(0).await;
		assert!(!whole, "{backend} finished a group missing pictures");
		assert_eq!(transcode.fetch(4).await, (vec![4, 5, 6, 7], true), "{backend}");
	}
}

/// The open-GOP group comes out whole on every backend that can start at it, less the pictures
/// leading its keyframe, even where a flush leaves the decoder the references they need: a fetch of
/// the group has none.
#[tokio::test(start_paused = true)]
async fn a_live_open_gop_is_whole() {
	let backends = [
		"kodecs-h264",
		#[cfg(target_os = "macos")]
		"videotoolbox",
	];
	for backend in backends {
		let [first, second] = open_gop();
		let transcode = Transcode::new(backend, &first[0]).await;
		let mut live = transcode.live().await;
		for (group, want) in [(first, 0..13), (second, 16..29)] {
			media_group(&transcode.source, Open::Append, group).finish().unwrap();
			let mut output = live.next_group().await.unwrap().unwrap();
			assert_eq!(read(&mut output).await, (want.collect(), true), "{backend}");
		}
	}
}

/// A fetch decodes the open-GOP group on a new decoder, which has none of the GOP before.
#[tokio::test(start_paused = true)]
async fn a_fetched_open_gop_is_whole() {
	let backends = [
		"kodecs-h264",
		#[cfg(target_os = "macos")]
		"videotoolbox",
	];
	for backend in backends {
		let groups = open_gop();
		let transcode = Transcode::new(backend, &groups[0][0]).await;
		for group in groups {
			media_group(&transcode.source, Open::Append, group).finish().unwrap();
		}
		assert_eq!(transcode.fetch(16).await, ((16..29).collect(), true), "{backend}");
	}
}

/// A decoder can't start at a damaged keyframe, so a fetch of that group has no pictures at all.
/// It is aborted rather than finished empty.
#[tokio::test(start_paused = true)]
async fn a_fetched_open_gop_its_decoder_cannot_start_at_is_aborted() {
	let mut groups = open_gop();
	let keyframe = &mut groups[1][0].payload;
	*keyframe = keyframe.slice(..keyframe.len() / 2);
	let transcode = Transcode::new("kodecs-h264", &groups[0][0]).await;
	for group in groups {
		media_group(&transcode.source, Open::Append, group).finish().unwrap();
	}
	assert_eq!(transcode.fetch(0).await, ((0..13).collect(), true));
	assert_eq!(transcode.fetch(16).await, (vec![], false));
}
