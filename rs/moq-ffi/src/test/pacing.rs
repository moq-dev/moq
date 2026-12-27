//! Writers paced behind their slowest reader.

use super::*;

/// One MiB of frame, so a few dozen run past a group's 32 MiB cache.
const MIB: usize = 1024 * 1024;

/// Write `frames` MiB frames into a fresh group behind a reader that took only the first,
/// waiting on `ready` before each later one when `paced`. Returns the writer's progress, its task, and
/// the reader.
async fn write_ahead_of_a_slow_reader(
	frames: usize,
	paced: bool,
) -> (
	Arc<std::sync::atomic::AtomicUsize>,
	tokio::task::JoinHandle<Result<(), MoqError>>,
	Arc<MoqGroupConsumer>,
	Arc<MoqBroadcastProducer>,
	Arc<MoqTrackProducer>,
) {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let frame = move || MoqFrame {
		payload: vec![7; MIB],
		timestamp: MoqTimestamp::unscaled(0),
	};
	let group = track.append_group(frame()).unwrap();
	let reader = group.consume().unwrap();

	// The reader holds the group and takes the first frame, then stalls.
	let first = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("no first frame")
		.unwrap();
	assert_eq!(first.map(|frame| frame.payload.len()), Some(MIB));

	let written = Arc::new(std::sync::atomic::AtomicUsize::new(1));
	let writer = {
		let group = group.clone();
		let written = written.clone();
		tokio::spawn(async move {
			for _ in 1..frames {
				if paced {
					group.ready(MIB as u64).await?;
				}
				group.write_frame(frame())?;
				written.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			}
			group.finish()
		})
	};
	(written, writer, reader, broadcast, track)
}

/// A writer awaiting `ready` stops a window ahead of a stalled reader instead of running
/// past the cache, and the reader then takes every frame, as TCP backpressure would.
#[tokio::test(start_paused = true)]
async fn ready_paces_a_writer_behind_a_slow_reader() {
	const FRAMES: usize = 48;
	let (written, writer, reader, _broadcast, _track) = write_ahead_of_a_slow_reader(FRAMES, true).await;

	// The writer polls in place on this runtime, whose paused clock moves only once it parks:
	// it has run as far as it can while the reader stalls.
	kio::clock::sleep(Duration::from_millis(1)).await;
	let ahead = written.load(std::sync::atomic::Ordering::SeqCst);
	assert!(!writer.is_finished(), "the writer never waited");
	assert!(
		ahead > 1 && ahead < 32,
		"{ahead} MiB written past a reader one frame in"
	);

	let mut read = 1;
	while let Some(frame) = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("the read stalled")
		.expect("a paced reader is never evicted")
	{
		assert_eq!(frame.payload.len(), MIB);
		read += 1;
	}
	assert_eq!(read, FRAMES);
	kio::clock::timeout(TIMEOUT, writer)
		.await
		.expect("the writer stalled")
		.unwrap()
		.unwrap();
}

/// Without `ready`, the same writer runs past the cache and the stalled reader is evicted.
#[tokio::test]
async fn an_unpaced_writer_evicts_a_slow_reader() {
	let (_written, writer, reader, _broadcast, _track) = write_ahead_of_a_slow_reader(48, false).await;
	kio::clock::timeout(TIMEOUT, writer)
		.await
		.expect("the writer stalled")
		.unwrap()
		.unwrap();
	let failed = kio::clock::timeout(TIMEOUT, async {
		loop {
			match reader.read_frame().await {
				Ok(Some(_)) => continue,
				Ok(None) => return None,
				Err(err) => return Some(err),
			}
		}
	})
	.await
	.expect("the read stalled");
	assert!(failed.is_some(), "the stalled reader kept every frame");
}

/// `ready` fails once the group is aborted through its handle.
#[tokio::test]
async fn ready_after_abort_is_closed() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"")).unwrap();
	group.abort().unwrap();
	assert!(matches!(group.ready(1).await, Err(MoqError::Closed)));
}

/// Two calls waiting on the same group both wake once the reader drains, though the group
/// keeps only one writer waker.
#[tokio::test]
async fn concurrent_ready_calls_all_wake() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let frame = move || MoqFrame {
		payload: vec![7; MIB],
		timestamp: MoqTimestamp::unscaled(0),
	};
	let group = track.append_group(frame()).unwrap();
	let reader = group.consume().unwrap();
	assert!(
		kio::clock::timeout(TIMEOUT, reader.read_frame())
			.await
			.unwrap()
			.unwrap()
			.is_some()
	);
	// Run the window full while the reader stalls one frame in.
	for _ in 0..24 {
		group.write_frame(frame()).unwrap();
	}

	let waits = [
		spawn_parked(ready(group.clone())).await,
		spawn_parked(ready(group.clone())).await,
	];
	assert!(waits.iter().all(|wait| !wait.is_finished()), "the window was not full");

	// A read that makes room wakes both calls, which run when this task yields. Read no
	// more than was written: the group never ends, so a read past its last frame waits forever.
	for _ in 0..24 {
		if waits.iter().all(|wait| wait.is_finished()) {
			break;
		}
		kio::clock::timeout(TIMEOUT, reader.read_frame())
			.await
			.expect("the read stalled")
			.unwrap()
			.expect("the group ended early");
		tokio::task::yield_now().await;
	}
	for wait in waits {
		kio::clock::timeout(TIMEOUT, wait)
			.await
			.expect("a ready call was stranded")
			.unwrap()
			.unwrap();
	}

	async fn ready(group: Arc<MoqGroupProducer>) -> Result<(), MoqError> {
		group.ready(MIB as u64).await
	}
}

/// A call waiting for room ends with `Closed` once the group is aborted.
#[tokio::test]
async fn a_waiting_ready_ends_on_abort() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();
	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"")).unwrap();
	// No reader holds the group, so the call waits.
	let wait = {
		let group = group.clone();
		spawn_parked(async move { group.ready(1).await }).await
	};
	assert!(!wait.is_finished());
	group.abort().unwrap();
	let result = kio::clock::timeout(TIMEOUT, wait)
		.await
		.expect("ready stranded")
		.unwrap();
	assert!(matches!(result, Err(MoqError::Closed)), "{result:?}");
}

/// UniFFI's waker runs the foreign continuation on the waking thread, and a binding may poll
/// the woken call right there. A group call that wakes a parked `ready` must release the group
/// first, or that inline poll deadlocks on it.
#[tokio::test]
async fn group_calls_wake_ready_after_unlocking() {
	type Ready = std::pin::Pin<Box<dyn Future<Output = Result<(), MoqError>> + Send>>;

	/// Polls its call inline on every wake, as an unconfined coroutine would.
	struct Inline {
		ready: std::sync::Mutex<Ready>,
		result: std::sync::Mutex<Option<Result<(), MoqError>>>,
	}
	impl Inline {
		fn park(group: &Arc<MoqGroupProducer>) -> Arc<Self> {
			let group = group.clone();
			let inline = Arc::new(Self {
				ready: std::sync::Mutex::new(Box::pin(async move { group.ready(1).await })),
				result: Default::default(),
			});
			inline.poll();
			assert!(inline.result.lock().unwrap().is_none(), "no reader holds the group yet");
			inline
		}
		fn poll(self: &Arc<Self>) {
			// The call wakes itself while it ends; that wake has nothing left to poll.
			let Ok(mut ready) = self.ready.try_lock() else { return };
			let waker = std::task::Waker::from(self.clone());
			if let std::task::Poll::Ready(result) = ready.as_mut().poll(&mut std::task::Context::from_waker(&waker)) {
				*self.result.lock().unwrap() = Some(result);
			}
		}
	}
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			self.poll();
		}
	}

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("tcp".into(), None).unwrap();

	let group = track.append_group(frame(MoqTimestamp::unscaled(0), b"")).unwrap();
	let parked = Inline::park(&group);
	let _reader = group.consume().unwrap();
	let result = parked.result.lock().unwrap().take();
	assert!(matches!(result, Some(Ok(()))), "{result:?}");

	let group = track.append_group(frame(MoqTimestamp::unscaled(1), b"")).unwrap();
	let parked = Inline::park(&group);
	group.abort().unwrap();
	let result = parked.result.lock().unwrap().take();
	assert!(matches!(result, Some(Err(MoqError::Closed))), "{result:?}");

	let group = track.append_group(frame(MoqTimestamp::unscaled(2), b"")).unwrap();
	let parked = Inline::park(&group);
	group.skip().unwrap();
	let result = parked.result.lock().unwrap().take();
	assert!(matches!(result, Some(Err(MoqError::Closed))), "{result:?}");
}
