//! Reads cancelled, polled, and raced as a generated binding drives them.

use super::*;

/// Drives reads through uniffi's `RustFuture` the way a foreign binding does.
mod rust_future {
	use std::sync::{Condvar, Mutex};

	use uniffi::{Handle, LiftArgsError, RustFuturePoll};

	use crate::error::MoqError;
	use crate::media::MoqFrame;

	/// Each continuation uniffi called, by the `data` its poll was given.
	static CONTINUATIONS: Mutex<Vec<(u64, RustFuturePoll)>> = Mutex::new(Vec::new());
	/// Notified on each continuation.
	static CALLED: Condvar = Condvar::new();

	extern "C" fn continuation(data: u64, poll: RustFuturePoll) {
		CONTINUATIONS.lock().unwrap().push((data, poll));
		CALLED.notify_all();
	}

	/// Wait for a continuation for `data`, then take every one called for it.
	fn wait_called(data: u64) -> Vec<RustFuturePoll> {
		let continuations = CONTINUATIONS.lock().unwrap();
		let (continuations, timeout) = CALLED
			.wait_timeout_while(continuations, super::TIMEOUT, |continuations| {
				!continuations.iter().any(|(d, _)| *d == data)
			})
			.unwrap();
		assert!(!timeout.timed_out(), "the read never woke");
		drop(continuations);
		called(data)
	}

	/// Take the continuations called for `data`.
	fn called(data: u64) -> Vec<RustFuturePoll> {
		let mut continuations = CONTINUATIONS.lock().unwrap();
		let (called, rest) = continuations.drain(..).partition(|(d, _)| *d == data);
		*continuations = rest;
		called.into_iter().map(|(_, poll)| poll).collect::<Vec<_>>()
	}

	/// A read as a foreign future, resolving to the frame's payload.
	pub(super) struct Read {
		handle: Handle,
		data: u64,
	}

	impl Read {
		pub(super) fn start<F>(read: F, data: u64) -> Self
		where
			F: Future<Output = Result<Option<MoqFrame>, MoqError>> + Send + 'static,
		{
			let handle = uniffi::rust_future_new(
				async move {
					let frame = read.await.expect("read failed").expect("read ended");
					Ok::<u8, LiftArgsError>(frame.payload[0])
				},
				crate::UniFfiTag,
			);
			let read = Self { handle, data };
			read.poll();
			read
		}

		fn poll(&self) {
			// SAFETY: the handle is live until `Drop` frees it.
			unsafe { uniffi::rust_future_poll::<u8>(self.handle.clone(), continuation, self.data) }
		}

		/// Whether the read is still parked: no continuation since its last poll.
		pub(super) fn parked(&self) -> bool {
			called(self.data).is_empty()
		}

		/// Stop polling without freeing, which is all `rust_future_cancel` does: Kotlin and Swift
		/// leave this window open until they free the future.
		pub(super) fn cancel(&self) {
			// SAFETY: the handle is live until `Drop` frees it.
			unsafe { uniffi::rust_future_cancel::<u8>(self.handle.clone()) };
			assert_eq!(
				called(self.data),
				[RustFuturePoll::Ready],
				"cancel resolves the continuation"
			);
		}

		/// Poll on every wake until ready, then complete the read.
		pub(super) fn finish(&self) -> u8 {
			while !wait_called(self.data).contains(&RustFuturePoll::Ready) {
				self.poll();
			}
			let mut status = uniffi::RustCallStatus::default();
			// SAFETY: the handle is live, and its continuation reported it ready.
			let value = unsafe { uniffi::rust_future_complete::<u8>(self.handle.clone(), &mut status) };
			assert_eq!(status.code, uniffi::RustCallStatusCode::Success);
			value
		}
	}

	impl Drop for Read {
		fn drop(&mut self) {
			// SAFETY: freed once, here.
			unsafe { uniffi::rust_future_free::<u8>(self.handle.clone()) };
		}
	}
}

/// A read the foreign side cancelled but has not freed yet holds nothing the next read on the
/// same handle needs, so the next read resolves while the first is still allocated.
fn cancelled_unfreed_read_does_not_block_the_next<F, Fut>(read: F, write: impl FnOnce(), data: u64)
where
	F: Fn() -> Fut,
	Fut: Future<Output = Result<Option<MoqFrame>, MoqError>> + Send + 'static,
{
	let first = rust_future::Read::start(read(), data);
	assert!(first.parked(), "the first read parks");
	first.cancel();

	let second = rust_future::Read::start(read(), data + 1);
	write();
	assert_eq!(
		second.finish(),
		7,
		"the second read gets the frame written after the cancel"
	);
	drop(second);
	drop(first);
}

#[test]
fn raw_read_frame_cancelled_unfreed_does_not_block_the_next() {
	let (_broadcast, track, consumer) = raw_track();
	cancelled_unfreed_read_does_not_block_the_next(
		|| {
			let consumer = consumer.clone();
			async move { consumer.read_frame().await }
		},
		|| track.write_frame(group_frame(&[7])).unwrap(),
		100,
	);
}

#[test]
fn raw_group_read_frame_cancelled_unfreed_does_not_block_the_next() {
	let (_broadcast, track, _consumer) = raw_track();
	let group = track.append_group(group_frame(&[7])).unwrap();
	let consumer = group.consume().unwrap();
	let read = || {
		let consumer = consumer.clone();
		async move { consumer.read_frame().await }
	};
	assert_eq!(
		rust_future::Read::start(read(), 199).finish(),
		7,
		"frame 0 reads at once"
	);
	cancelled_unfreed_read_does_not_block_the_next(read, || group.write_frame(group_frame(&[7])).unwrap(), 200);
}

/// A `read_frame` parked on a group whose first frame is still arriving moves on when
/// `next_group` takes that group from it, rather than waiting for a frame it no longer reads.
#[tokio::test]
async fn raw_read_frame_moves_on_when_next_group_takes_its_group() {
	let (_broadcast, track, consumer) = streaming_track_with(Some(MoqSubscription {
		delay: MoqDelay { min: None, max: None },
		..moq_subscription_defaults()
	}));

	let open = open_frame(&track, 0, 1);
	let read = {
		let consumer = consumer.clone();
		spawn_parked(async move { consumer.read_frame().await }).await
	};
	wait_group_acquired(open.group().demand()).await;
	assert!(!read.is_finished(), "the open group has no whole frame yet");

	let taken = kio::clock::timeout(TIMEOUT, consumer.next_group())
		.await
		.expect("next_group timed out")
		.unwrap()
		.expect("expected the open group");
	assert_eq!(taken.start(), 0);

	let later = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(1).unwrap(),
			b"later".as_slice(),
		))
		.unwrap();
	later.finish().unwrap();
	let frame = kio::clock::timeout(TIMEOUT, read)
		.await
		.expect("the parked read_frame never moved on")
		.expect("read task panicked")
		.unwrap()
		.expect("expected the later group's frame");
	assert_eq!(frame.payload, b"later");
	drop(open);
}

/// An unconfined host can resume a parked read on the thread closing the broadcast.
#[test]
fn broadcast_close_allows_inline_reader_reentry() {
	struct Inline(std::sync::Mutex<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>);
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			// Ignore a self-wake while the read completes.
			if let Ok(mut read) = self.0.try_lock() {
				let waker = std::task::Waker::from(self.clone());
				let _ = read.as_mut().poll(&mut std::task::Context::from_waker(&waker));
			}
		}
	}

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("data".into(), None).unwrap();
	let reader = track.consume_ordered(None).unwrap();
	let callback = broadcast.clone();
	let (done, resumed) = std::sync::mpsc::channel();
	let inline = Arc::new(Inline(std::sync::Mutex::new(Box::pin(async move {
		assert!(reader.read_frame().await.is_err());
		assert!(
			callback.owner.state.try_lock().is_ok(),
			"broadcast locked during reader wake"
		);
		assert!(matches!(callback.consume(), Err(MoqError::Closed)));
		callback.close().unwrap();
		done.send(std::thread::current().id()).unwrap();
	}))));
	let waker = std::task::Waker::from(inline.clone());
	assert!(
		inline
			.0
			.lock()
			.unwrap()
			.as_mut()
			.poll(&mut std::task::Context::from_waker(&waker))
			.is_pending()
	);
	broadcast.close().unwrap();
	assert_eq!(resumed.try_recv().unwrap(), std::thread::current().id());
}

/// UniFFI's waker runs the foreign continuation on the waking thread, and a binding may poll
/// the woken call right there. `next_group` taking a parked `read_frame`'s group wakes that
/// read, so it must have released the track's state by then, or the inline poll deadlocks.
#[tokio::test]
async fn raw_next_group_wakes_read_frame_after_unlocking() {
	type Read = std::pin::Pin<Box<dyn Future<Output = Result<Option<MoqFrame>, MoqError>> + Send>>;

	/// Polls its read inline on every wake, as an unconfined coroutine would.
	struct Inline {
		read: std::sync::Mutex<Read>,
		polls: std::sync::atomic::AtomicUsize,
	}
	impl Inline {
		fn poll(self: &Arc<Self>) -> std::task::Poll<Result<Option<MoqFrame>, MoqError>> {
			// The read wakes itself while it ends; that wake has nothing left to poll.
			let Ok(mut read) = self.read.try_lock() else {
				return std::task::Poll::Pending;
			};
			self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			let waker = std::task::Waker::from(self.clone());
			read.as_mut().poll(&mut std::task::Context::from_waker(&waker))
		}
	}
	impl std::task::Wake for Inline {
		fn wake(self: Arc<Self>) {
			let _ = self.poll();
		}
	}

	let (_broadcast, track, consumer) = streaming_track_with(Some(MoqSubscription {
		delay: MoqDelay { min: None, max: None },
		..moq_subscription_defaults()
	}));
	let open = open_frame(&track, 0, 1);

	let reader = consumer.clone();
	let inline = Arc::new(Inline {
		read: std::sync::Mutex::new(Box::pin(async move { reader.read_frame().await })),
		polls: Default::default(),
	});
	assert!(inline.poll().is_pending(), "the open group has no frame yet");

	let taken = kio::clock::timeout(TIMEOUT, consumer.next_group())
		.await
		.expect("next_group timed out")
		.unwrap()
		.expect("expected the open group");
	assert_eq!(taken.start(), 0);
	assert_eq!(
		inline.polls.load(std::sync::atomic::Ordering::SeqCst),
		2,
		"next_group should wake the parked read once"
	);
	drop(open);
}

/// Reads parked together on one track each wake, and between them take every group once,
/// whether they go through `read_frame` or `next_group`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn raw_track_concurrent_reads_take_every_group_once() {
	const GROUPS: u64 = 200;
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast
		.publish_track("events".into(), Some(unlimited_info()))
		.unwrap();
	// No age limit, so a group nobody has read yet is never skipped for a newer one.
	let consumer = track
		.consume_ordered(Some(MoqSubscription {
			delay: MoqDelay { min: None, max: None },
			..moq_subscription_defaults()
		}))
		.unwrap();

	// Each reader returns the group starts it took: a frame's payload names its group.
	let frames = |consumer: Arc<MoqOrderedTrackConsumer>| {
		tokio::spawn(async move {
			let mut taken = Vec::new();
			while let Some(frame) = consumer.read_frame().await.unwrap() {
				taken.push(u64::from_be_bytes(frame.payload.try_into().unwrap()));
			}
			taken
		})
	};
	let groups = |consumer: Arc<MoqOrderedTrackConsumer>| {
		tokio::spawn(async move {
			let mut taken = Vec::new();
			while let Some(group) = consumer.next_group().await.unwrap() {
				taken.push(group.start());
			}
			taken
		})
	};
	let readers = [
		frames(consumer.clone()),
		frames(consumer.clone()),
		groups(consumer.clone()),
		groups(consumer.clone()),
	];
	ffi_caught_up().await;

	for start in 0..GROUPS {
		let group = track.append_group(frame(us(start), &start.to_be_bytes())).unwrap();
		group.finish().unwrap();
		if start % 8 == 0 {
			tokio::task::yield_now().await;
		}
	}
	track.finish().unwrap();

	let mut taken = Vec::new();
	let mut each = Vec::new();
	for reader in readers {
		let reader = kio::clock::timeout(TIMEOUT, reader)
			.await
			.expect("a parked read never woke")
			.expect("reader panicked");
		each.push(reader.len());
		taken.extend(reader);
	}
	taken.sort_unstable();
	assert_eq!(taken, (0..GROUPS).collect::<Vec<_>>(), "per reader: {each:?}");
}
