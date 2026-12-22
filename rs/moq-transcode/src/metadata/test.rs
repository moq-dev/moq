use super::*;
use moq_net::Timestamp;

const NAME: &str = "video";

fn at(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

fn info() -> track::Info {
	// What a rung declares, history included.
	hang::container::track_info(0).with_timescale(moq_net::Timescale::MILLI)
}

/// A source track, and an output serving its timing under the same name.
struct Rig {
	track: track::Producer,
	output: broadcast::Consumer,
	retire: tokio::sync::watch::Sender<bool>,
	serving: tokio::task::JoinHandle<()>,
	_source: broadcast::Producer,
	_output: broadcast::Producer,
	_ending: tokio::sync::watch::Sender<bool>,
}

impl Rig {
	/// Served from the first reader, which takes `first`.
	async fn new(first: Range) -> (Self, meta::Ordered) {
		let source = broadcast::Info::new().produce();
		let track = source.create_track(NAME, info()).unwrap();
		Self::over(source, track, first).await
	}

	async fn over(source: broadcast::Producer, track: track::Producer, first: Range) -> (Self, meta::Ordered) {
		let output = broadcast::Info::new().produce();
		output.serve_timestamps();
		let mut requests = output.requests();
		let consumer = output.consume();
		let pending = consumer.timestamps(NAME).unwrap().subscribe(only(first));
		let request = requests.requested_track().await.unwrap();
		assert!(request.meta());
		let (_ending, ending) = Retire::channel();
		let (retire, retired) = Retire::channel();
		let timing = Timing {
			broadcast: source.consume(),
			name: NAME.into(),
			scale: Some(moq_net::Timescale::MILLI),
			same: false,
			retire: retired,
			ending,
		};
		let handler = request.requests();
		let serving = tokio::spawn(timing.serve(request.accept(info()), handler));
		let reader = pending.await.unwrap().ordered();
		let rig = Self {
			track,
			output: consumer,
			retire,
			serving,
			_source: source,
			_output: output,
			_ending,
		};
		(rig, reader)
	}

	async fn read(&self, range: Range) -> meta::Ordered {
		let timing = self.output.timestamps(NAME).unwrap();
		timing.subscribe(only(range)).await.unwrap().ordered()
	}
}

fn only(range: Range) -> Subscription {
	Subscription::default().with_ranges([range])
}

fn open(track: &track::Producer, start: u64) -> group::Producer {
	let frame = moq_net::frame::Frame::new(at(start), vec![0; 8]);
	track.append_group(frame).unwrap()
}

fn write(track: &track::Producer, start: u64, end: u64) {
	open(track, start).finish_at(end).unwrap();
}

/// The next group's boundaries, which name no frame.
async fn boundary(reader: &mut meta::Ordered) -> Option<(u64, Option<u64>)> {
	let mut group = reader.next_group().await.unwrap()?;
	assert!(group.next_frame().await.unwrap().is_none());
	Some((group.start, group.end()))
}

/// Joining at the live edge says nothing of the groups before it, so another reader still gets
/// them from the source.
#[tokio::test]
async fn history_stays_available_behind_a_live_join() {
	let source = broadcast::Info::new().produce();
	let track = source.create_track(NAME, info()).unwrap();
	for start in [0, 10, 20] {
		write(&track, start, start + 10);
	}
	let (rig, mut live) = Rig::over(source, track, Range::from(Start::LATEST)).await;
	assert_eq!(boundary(&mut live).await, Some((20, Some(30))));

	let mut history = rig.read(Range::from(Start::Time(0)).with_end(25)).await;
	for start in [0, 10, 20] {
		assert_eq!(boundary(&mut history).await, Some((start, Some(start + 10))));
	}
	assert_eq!(boundary(&mut history).await, None);

	// Newest first, and from a time inside a group.
	let range = Range::from(Start::Time(5)).with_end(15).with_order(Order::Descending);
	let mut history = rig.read(range).await;
	assert_eq!(boundary(&mut history).await, Some((0, Some(10))));
	assert_eq!(boundary(&mut history).await, Some((10, Some(20))));
}

/// A pause between groups is no group: a reader starting in one gets the group after it, even
/// while only an older one than the group before it is held here.
#[tokio::test]
async fn a_pause_is_passed_over() {
	let source = broadcast::Info::new().produce();
	let track = source.create_track(NAME, info()).unwrap();
	for start in [0, 10, 50, 60] {
		write(&track, start, start + 10);
	}
	let (rig, mut live) = Rig::over(source, track, Range::from(Start::LATEST)).await;
	assert_eq!(boundary(&mut live).await, Some((60, Some(70))));
	let mut oldest = rig.read(Range::from(Start::Time(0)).with_end(5)).await;
	assert_eq!(boundary(&mut oldest).await, Some((0, Some(10))));
	let mut history = rig.read(Range::from(Start::Time(30)).with_end(55)).await;
	assert_eq!(boundary(&mut history).await, Some((50, Some(60))));
	assert_eq!(boundary(&mut history).await, None);
	let mut pause = rig.read(Range::from(Start::Time(30)).with_end(40)).await;
	assert_eq!(boundary(&mut pause).await, None);
}

/// An older group held here with no declared end could reach a pause it knows nothing of, so the
/// source's own placement decides.
#[tokio::test]
async fn an_endless_older_group_does_not_reach_a_pause() {
	let source = broadcast::Info::new().produce();
	let track = source.create_track(NAME, info()).unwrap();
	open(&track, 0).finish().unwrap();
	for start in [10, 60] {
		write(&track, start, start + 10);
	}
	let (rig, mut live) = Rig::over(source, track, Range::from(Start::LATEST)).await;
	assert_eq!(boundary(&mut live).await, Some((60, Some(70))));
	let mut oldest = rig.read(Range::from(Start::Time(0)).with_end(5)).await;
	assert_eq!(boundary(&mut oldest).await, Some((0, None)));
	let mut history = rig.read(Range::from(Start::Time(30))).await;
	assert_eq!(boundary(&mut history).await, Some((60, Some(70))));
}

/// A group the source loses ends early here too, without ending the track or holding back the
/// groups after it.
#[tokio::test]
async fn a_lost_group_costs_only_itself() {
	let (rig, mut reader) = Rig::new(Range::from(Start::Oldest)).await;
	let lost = open(&rig.track, 0);
	let mut group = reader.next_group().await.unwrap().unwrap();
	assert_eq!(group.start, 0);
	// Still open as its successor starts.
	write(&rig.track, 10, 20);
	assert_eq!(boundary(&mut reader).await, Some((10, Some(20))));
	lost.abort();
	assert!(group.next_frame().await.is_err());
	write(&rig.track, 20, 30);
	assert_eq!(boundary(&mut reader).await, Some((20, Some(30))));
}

/// The track finishes with its source, and drops unfinished as its rung retires.
#[tokio::test]
async fn it_ends_as_its_rung_does() {
	let (rig, mut reader) = Rig::new(Range::from(Start::LATEST)).await;
	write(&rig.track, 0, 10);
	assert_eq!(boundary(&mut reader).await, Some((0, Some(10))));
	drop(rig.track.finish().unwrap());
	assert_eq!(boundary(&mut reader).await, None);
	rig.serving.await.unwrap();

	// The open group still lands, and nothing after it.
	let (rig, mut reader) = Rig::new(Range::from(Start::LATEST)).await;
	let open = open(&rig.track, 0);
	let mut group = reader.next_group().await.unwrap().unwrap();
	rig.retire.send_replace(true);
	tokio::task::yield_now().await;
	write_after(&rig.track, open, 10);
	assert!(group.next_frame().await.unwrap().is_none());
	assert_eq!(group.end(), Some(10));
	rig.serving.await.unwrap();
}

/// Finish `open` at `end` and write the group after it.
fn write_after(track: &track::Producer, open: group::Producer, end: u64) {
	open.finish_at(end).unwrap();
	write(track, end, end + 10);
}

/// An open group nobody reads any more is given up, and the source with it. One still read is
/// kept however long it stays open.
#[tokio::test(start_paused = true)]
async fn an_unread_open_group_lets_go_of_the_source() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (rig, mut reader) = Rig::new(Range::from(Start::LATEST)).await;
	let demand = rig.track.demand();
	let _open = open(&rig.track, 0);
	let group = reader.next_group().await.unwrap().unwrap();
	drop(reader);
	let settle = || async {
		for _ in 0..16 {
			tokio::task::yield_now().await;
		}
	};
	settle().await;
	clock.advance(4 * GROUP_STALL).unwrap();
	settle().await;
	assert!(demand.wanted(), "a group still read was given up");
	drop(group);
	settle().await;
	clock.advance(GROUP_STALL).unwrap();
	settle().await;
	assert!(!demand.wanted(), "an unread group kept the source");
}
