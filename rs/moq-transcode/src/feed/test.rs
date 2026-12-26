use super::*;
use crate::testing::*;
use moq_net::frame::Frame;

/// A feed of a 320x240 avc3 source track named `video`, decoded in software.
fn feed(source: &moq_net::broadcast::Producer) -> Feed {
	video_feed(source, None)
}

/// Read one group off `listener`: its key, how many frames it carried, and whether it
/// ended whole rather than lost.
async fn read_group(listener: &mut Listener) -> (u64, usize, bool) {
	let Some(Item::Group(key)) = listener.recv().await else {
		panic!("expected a group to start");
	};
	let mut frames = 0;
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { .. } => frames += 1,
			Item::End(_) => return (key, frames, true),
			Item::Lost => return (key, frames, false),
			Item::Skip(_) | Item::Group(_) | Item::Finished => panic!("group {key} never ended"),
		}
	}
}

#[tokio::test]
async fn the_reported_join_can_be_ahead_of_local_frames() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut pictures = frames(0, 5);
	let rest = pictures.split_off(1);
	let mut writer = media_group(&track, Open::Append, pictures);
	let mut group = writer.consume();
	let subscriber = Groups::Independent(Box::new(track.subscribe(None)));
	let feed = feed(&source);
	let inner = &feed.inner;
	let container = moq_mux::catalog::hang::Wire::try_from(&inner.config).unwrap();
	let mut decoder = inner.config.open(&inner.decoder).await.unwrap();
	let (sender, mut receiver) = broadcast::channel(CAPACITY);
	let mut skips = Skips::default();
	// The publisher reported frame 2, but only frame 0 has arrived here.
	let decoding = decode_group::<VideoConfig>(
		&container,
		&mut decoder,
		&mut group,
		Position::new(0, 2),
		&mut skips,
		&subscriber,
		&sender,
	);
	tokio::pin!(decoding);
	assert!(futures_util::poll!(&mut decoding).is_pending());
	extend(&mut writer, rest);
	writer.finish().unwrap();
	assert!(matches!(decoding.await, Decoded::Whole));
	for index in 0..5 {
		let Item::Frame { ready, .. } = receiver.try_recv().unwrap() else {
			panic!("expected picture")
		};
		assert_eq!(ready.is_some(), index > 2);
	}
}

/// A cold start decodes the cached current group as fast as the decoder runs, while a rung
/// reads nothing until its encoder opens. A whole GOP waits for it rather than lagging it
/// out of the very group a viewer joined on.
#[tokio::test]
async fn a_cold_start_keeps_a_whole_cached_gop_for_a_slow_rung() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	// Reads nothing until the decode is through the burst, as a rung opening its encoder.
	let mut slow = feed.listen();
	// Reads eagerly, which tells when that is.
	let mut eager = feed.listen();

	// Two seconds at 30 fps, cached whole by the time the feed reads it.
	let group = media_group(&track, Open::Append, frames(0, 60));
	group.finish().unwrap();

	assert_eq!(read_group(&mut eager).await, (0, 60, true));
	assert_eq!(read_group(&mut slow).await, (0, 60, true), "the slow rung lost the GOP");
}

/// A cold start decodes from the latest group, however recent the cached ones below it, and
/// keeps every later one until a budget from the live edge no longer reaches below the join.
#[tokio::test(start_paused = true)]
async fn a_cold_start_never_decodes_below_its_join() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let group = |first: u64| {
		let group = media_group(&track, Open::Append, frames(first, 2));
		group.finish_at((first + 2) * FRAME).unwrap();
	};
	let asked = || track.subscription().expect("the feed's subscription").ranges.to_vec();
	// Each a fraction of the budget behind the next.
	for first in [0, 2, 4] {
		group(first);
	}
	let feed = feed(&source);
	let mut listener = feed.listen();
	assert_eq!(read_group(&mut listener).await, (4 * FRAME, 2, true));
	assert_eq!(asked(), asking(Start::Time(4 * FRAME)).ranges.to_vec());

	group(6);
	assert_eq!(read_group(&mut listener).await, (6 * FRAME, 2, true));
	assert_eq!(asked(), asking(Start::Time(4 * FRAME)).ranges.to_vec());

	tokio::time::advance(SUPERSEDED).await;
	for first in [8, 10] {
		group(first);
		assert_eq!(read_group(&mut listener).await, (first * FRAME, 2, true));
		let budgeted = Start::Live {
			min: None,
			max: Some(SUPERSEDED),
		};
		assert_eq!(asked(), asking(budgeted).ranges.to_vec());
	}
}

/// A decoder that fell behind rejoins near the live edge rather than decoding every group that landed
/// meanwhile: it passes over the ones superseded for longer than the budget.
#[tokio::test(start_paused = true)]
async fn an_overloaded_feed_passes_over_what_was_superseded() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	// Just over a second each, at 30 fps.
	const LONG: u64 = 31;
	let group = |index: u64| {
		let group = media_group(&track, Open::Append, frames(index * LONG, 2));
		group.finish_at((index + 1) * LONG * FRAME).unwrap();
	};
	let feed = feed(&source);
	let mut listener = feed.listen();
	group(0);
	assert_eq!(read_group(&mut listener).await, (0, 2, true));
	tokio::time::advance(SUPERSEDED).await;
	group(1);
	assert_eq!(read_group(&mut listener).await, (LONG * FRAME, 2, true));

	for index in 2..=6 {
		group(index);
	}
	// Group 5 ends where the newest begins.
	for index in [5, 6] {
		assert_eq!(read_group(&mut listener).await, (index * LONG * FRAME, 2, true));
	}
}

/// What the feed says around a source's groups, its frames left out.
#[derive(Debug, PartialEq)]
enum Seen {
	Skip(std::ops::Range<u64>),
	Group(u64),
	End(Option<u64>),
	Lost,
}

/// The next item that isn't a frame.
async fn next_seen(listener: &mut Listener) -> Seen {
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { .. } => {}
			Item::Skip(groups) => return Seen::Skip(groups),
			Item::Group(key) => return Seen::Group(key),
			Item::End(end) => return Seen::End(end),
			Item::Lost => return Seen::Lost,
			Item::Finished => panic!("the source ended"),
		}
	}
}

/// The starts a source skips between its media-timed groups reach every listener ahead of the
/// group above them, across a pause past a whole group's End and past a lost group too.
#[tokio::test]
async fn the_source_skips_reach_the_listeners() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut listener = feed.listen();
	let mut demand = track.demand();
	while !demand.wanted_changed().await.unwrap() {}
	// Held, so a group can be created without skipping below it, and a skip can land late.
	let requests = track.requests();

	// Two frames, then a pause: the group ends whole well before the next one starts.
	let first = media_group(&track, Open::Append, frames(0, 2));
	first.finish_at(2 * FRAME).unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
	assert_eq!(next_seen(&mut listener).await, Seen::End(Some(2 * FRAME)));

	// Appending says nothing starts since the previous group, which the feed names in full.
	let lost = media_group(&track, Open::Append, frames(60, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(1..60 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(60 * FRAME));
	lost.abort();
	assert_eq!(next_seen(&mut listener).await, Seen::Lost);

	let last = media_group(&track, Open::Append, frames(150, 2));
	last.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(60 * FRAME + 1..150 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(150 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// A group the source created without skipping below it may still have neighbors there.
	let unproven = media_group(&track, Open::Create(&requests), frames(200, 2));
	unproven.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(200 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// A skip landing after the group above it, while the source pauses, is named at once.
	requests.skip_groups(150 * FRAME + 1..200 * FRAME);
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(150 * FRAME + 1..200 * FRAME));
	let next = media_group(&track, Open::Append, frames(250, 2));
	next.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(200 * FRAME + 1..250 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(250 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// One landing while the group above it is still arriving is named with its next frame,
	// not held until a group that may never come.
	let mut open = media_group(&track, Open::Create(&requests), frames(300, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(300 * FRAME));
	requests.skip_groups(250 * FRAME + 1..300 * FRAME);
	extend(&mut open, frames(302, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(250 * FRAME + 1..300 * FRAME));
	open.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));
}

/// A source packet that fails to decode costs its own group: every listener hears it lost,
/// and the next group decodes whole on the reset decoder rather than the feed dying with it.
#[tokio::test]
async fn a_corrupt_packet_costs_only_its_group() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut listener = feed.listen();

	let mut corrupt = media_group(&track, Open::Append, frames(0, 2));
	// A truncated container timestamp: no hang frame at all.
	corrupt
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(66_666).unwrap(),
			&[0xffu8][..],
		))
		.unwrap();
	extend(&mut corrupt, frames(3, 2));
	corrupt.finish().unwrap();
	let (key, _, whole) = read_group(&mut listener).await;
	assert_eq!((key, whole), (0, false), "the corrupt group ended whole");

	let clean = media_group(&track, Open::Append, frames(5, 2));
	clean.finish().unwrap();
	// The append skips the starts between, which the feed names ahead of the group.
	assert!(matches!(listener.recv().await, Some(Item::Skip(range)) if range.end == 5 * FRAME));
	assert_eq!(read_group(&mut listener).await, (5 * FRAME, 2, true));
}

/// A pull handle's demand rides the listeners' decode rather than opening its own: it reads the
/// very pictures they do. Alone it keeps the source subscribed and decoding with no queue behind
/// it, and dropping it lets the source go.
#[tokio::test]
async fn a_demand_shares_the_listeners_decode() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let slot = decoded::Producer::default();
	let mut pull = slot.consume();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	let wanted = track.demand();

	// The slot holds the feed's demand while the handle is open.
	writer.bind(&feed);
	crate::rung::until_wanted(&wanted, true).await.unwrap();
	let mut listener = feed.listen();
	media_group(&track, Open::Append, frames(0, 3)).finish().unwrap();
	let mut listened = Vec::new();
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { frame, .. } => listened.push(frame),
			Item::End(_) => break,
			Item::Group(_) | Item::Skip(_) => {}
			Item::Lost | Item::Finished => panic!("the group never ended"),
		}
	}
	assert_eq!(listened.len(), 3);
	let pulled = pull.next().await.unwrap();
	assert!(
		listened.iter().any(|frame| Arc::ptr_eq(frame, &pulled)),
		"the pull handle decoded on its own"
	);

	// The demand alone keeps decoding once the listener goes.
	drop(listener);
	media_group(&track, Open::Append, frames(3, 3)).finish().unwrap();
	while pull.next().await.unwrap().timestamp.as_micros().unwrap() != 5 * FRAME as u128 {}

	drop(pull);
	crate::rung::until_wanted(&wanted, false).await.unwrap();
}

/// A session that fails, here on a source track that does not exist yet, leaves the pull hold in
/// place, and [`Feed::revive`] starts a fresh one once there is something to read.
#[tokio::test]
async fn a_revived_feed_restarts_a_failed_session() {
	let source = moq_net::broadcast::Info::default().produce();
	let slot = decoded::Producer::default();
	let mut pull = slot.consume();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	writer.bind(&feed);
	// Attached to the session the hold started, so it sees that session die.
	let mut failed = feed.listen();
	assert!(failed.recv().await.is_none(), "the session outlived a missing track");
	drop(failed);

	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	feed.revive();
	crate::rung::until_wanted(&track.demand(), true).await.unwrap();
	media_group(&track, Open::Append, frames(0, 3)).finish().unwrap();
	while pull.next().await.unwrap().timestamp.as_micros().unwrap() != 2 * FRAME as u128 {}
}

/// A source whose packets script its decoder, which hands back which opened decoder took each.
#[derive(Clone)]
struct Scripted {
	config: hang::catalog::VideoConfig,
	log: Arc<Mutex<Vec<Call>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
	Open,
	Reset,
}

struct ScriptedDecoder {
	id: usize,
	log: Arc<Mutex<Vec<Call>>>,
	/// Every later packet fails, though a reset says it worked.
	wedged: bool,
	/// A reset fails too.
	dead: bool,
	/// Packets dropped without failing.
	dropped: u64,
}

const GOOD: &[u8] = b"good";
const CORRUPT: &[u8] = b"corrupt";
/// Decodes to nothing, without failing.
const DROPPED: &[u8] = b"dropped";
const WEDGE: &[u8] = b"wedge";
const KILL: &[u8] = b"kill";
/// No hang frame at all, which fails before any decoder sees it.
const UNPARSED: &[u8] = b"unparsed";

fn broken() -> Error {
	moq_net::TimeOverflow.into()
}

impl Source for Scripted {
	type Options = ();
	type Decoder = ScriptedDecoder;
	type Frame = usize;
	const CONTINUOUS: bool = false;

	fn wire(&self) -> Result<moq_mux::catalog::hang::Wire, Error> {
		self.config.wire()
	}

	async fn open(&self, _: &()) -> Result<ScriptedDecoder, Error> {
		let mut log = self.log.lock().unwrap();
		log.push(Call::Open);
		Ok(ScriptedDecoder {
			id: log.iter().filter(|call| **call == Call::Open).count(),
			log: self.log.clone(),
			wedged: false,
			dead: false,
			dropped: 0,
		})
	}

	async fn decode(
		decoder: &mut ScriptedDecoder,
		frame: moq_mux::container::Frame,
		_: bool,
		sender: &broadcast::Sender<Item<usize>>,
	) -> Result<(), Error> {
		decoder.wedged |= frame.payload == WEDGE;
		decoder.dead |= frame.payload == KILL;
		if !decoder.wedged && frame.payload == DROPPED {
			decoder.dropped += 1;
			return Ok(());
		}
		if decoder.wedged || frame.payload != GOOD {
			return Err(broken());
		}
		let _ = sender.send(Item::Frame {
			frame: decoder.id,
			ready: None,
		});
		Ok(())
	}

	async fn boundary(
		_: &mut ScriptedDecoder,
		_: Option<moq_net::Timestamp>,
		_: &broadcast::Sender<Item<usize>>,
	) -> Result<(), Error> {
		Ok(())
	}

	async fn lost(decoder: &mut ScriptedDecoder) -> Result<(), Error> {
		decoder.log.lock().unwrap().push(Call::Reset);
		if decoder.dead { Err(broken()) } else { Ok(()) }
	}

	fn dropped(decoder: &ScriptedDecoder) -> u64 {
		decoder.dropped
	}
}

/// Feed each group of packets, returning per group which decoder took each packet that decoded
/// and whether the group ended whole, and every open and reset the feed asked for.
async fn scripted(groups: &[&[&[u8]]]) -> (Vec<(Vec<usize>, bool)>, Vec<Call>) {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let log = Arc::new(Mutex::new(Vec::new()));
	let config = Scripted {
		config: hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
		log: log.clone(),
	};
	let mut listener = Feed::new(source.consume(), "video".into(), config, ()).listen();

	let mut seen = Vec::new();
	let mut index = 0;
	for packets in groups {
		let mut group: Option<moq_net::group::Producer> = None;
		for payload in *packets {
			let timestamp = moq_net::Timestamp::from_micros(index * FRAME).unwrap();
			index += 1;
			let mut buf = bytes::BytesMut::new();
			if *payload == UNPARSED {
				buf.extend_from_slice(&[0xff]);
			} else {
				let payload = bytes::Bytes::copy_from_slice(payload);
				hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
			}
			let frame = Frame::new(timestamp, buf.freeze());
			match &mut group {
				Some(group) => group.write_frame(frame).unwrap(),
				None => group = Some(track.append_group(frame).unwrap()),
			}
		}
		group.unwrap().finish().unwrap();

		let mut decoders = Vec::new();
		let whole = loop {
			match listener.recv().await.expect("the feed died") {
				Item::Frame { frame, .. } => decoders.push(frame),
				Item::End(_) => break true,
				Item::Lost => break false,
				Item::Group(_) | Item::Skip(_) => {}
				Item::Finished => panic!("the source ended"),
			}
		};
		seen.push((decoders, whole));
	}
	let log = log.lock().unwrap().clone();
	(seen, log)
}

/// A group that fails to parse or decode, or loses a packet silently, is lost, and the next decodes on the same decoder,
/// reset only when it took some of the lost one.
#[tokio::test]
async fn a_corrupt_group_keeps_its_decoder() {
	let clean = (vec![1, 1], true);
	assert_eq!(
		scripted(&[&[UNPARSED], &[GOOD, GOOD]]).await,
		(vec![(vec![], false), clean.clone()], vec![Call::Open]),
		"no packet reached the decoder"
	);
	assert_eq!(
		scripted(&[&[GOOD, UNPARSED, GOOD], &[GOOD, GOOD]]).await,
		(vec![(vec![1], false), clean.clone()], vec![Call::Open, Call::Reset]),
		"the group failed to parse part way"
	);
	assert_eq!(
		scripted(&[&[GOOD, CORRUPT, GOOD], &[GOOD, GOOD], &[CORRUPT], &[GOOD, GOOD]]).await,
		(
			vec![(vec![1], false), clean.clone(), (vec![], false), clean.clone()],
			vec![Call::Open, Call::Reset, Call::Reset]
		),
		"the decoder refused a packet"
	);
	assert_eq!(
		scripted(&[&[GOOD, DROPPED, GOOD], &[GOOD, GOOD], &[DROPPED], &[GOOD, GOOD]]).await,
		(
			vec![(vec![1, 1], false), clean.clone(), (vec![], false), clean],
			vec![Call::Open, Call::Reset, Call::Reset]
		),
		"the decoder dropped a packet without failing"
	);
}

/// A decoder whose reset fails is replaced, and so is one whose reset did not help: it fails the
/// next group it takes too.
#[tokio::test]
async fn a_decoder_that_cannot_be_reset_is_replaced() {
	assert_eq!(
		scripted(&[&[KILL], &[GOOD]]).await,
		(
			vec![(vec![], false), (vec![2], true)],
			vec![Call::Open, Call::Reset, Call::Open]
		),
		"the reset failed"
	);
	assert_eq!(
		scripted(&[&[WEDGE], &[UNPARSED], &[GOOD], &[GOOD]]).await,
		(
			vec![(vec![], false), (vec![], false), (vec![], false), (vec![2], true)],
			vec![Call::Open, Call::Reset, Call::Open]
		),
		"the reset did not help"
	);
}
