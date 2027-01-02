use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::task::{Context, Poll, Waker};

use super::*;

#[tokio::test]
async fn an_init_that_drops_its_reply_is_a_worker_failure() {
	let result = Worker::<(), ()>::open("test-codec", Teardown::Join, |_, _| {}).await;
	assert!(matches!(result, Err(Error::CodecGone(_))));
}

/// Open a worker whose codec stays in its init until `release` fires, then cancel
/// the open there. The flag is set once the thread leaves its init.
fn cancel_mid_init(teardown: Teardown, release: std_mpsc::Receiver<()>) -> Arc<AtomicBool> {
	let (started_tx, started_rx) = std_mpsc::channel();
	let exited = Arc::new(AtomicBool::new(false));
	let flag = exited.clone();
	let mut open = Box::pin(Worker::<(), ()>::open(
		"test-codec",
		teardown,
		move |ready, mut requests| {
			started_tx.send(()).unwrap();
			let _ = release.recv();
			// The cancelled open drops its sender before it waits for the thread.
			assert!(requests.blocking_recv().is_none());
			assert!(!ready.ok(()), "the open was cancelled");
			flag.store(true, Ordering::Release);
		},
	));
	assert!(open.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
	started_rx.recv().unwrap();
	drop(open);
	exited
}

#[test]
fn a_cancelled_open_joins_a_thread_still_in_its_init() {
	// Nothing holds the init, but it cannot finish before the open is dropped.
	let (release, held) = std_mpsc::channel();
	drop(release);
	let exited = cancel_mid_init(Teardown::Join, held);
	assert!(
		exited.load(Ordering::Acquire),
		"the cancelled open left its thread running"
	);
}

#[test]
fn a_cancelled_open_detaches_a_thread_still_in_its_init() {
	// Held until the drop has returned, so a drop that waited would deadlock here.
	let (release, held) = std_mpsc::channel();
	let exited = cancel_mid_init(Teardown::Detach, held);
	assert!(!exited.load(Ordering::Acquire));

	drop(release);
	join_detached();
	assert!(exited.load(Ordering::Acquire));
}

/// Regression: UniFFI can resume a host on the thread that woke it, so a failed open
/// may be taken, and its guard dropped, on the codec thread itself.
#[test]
fn a_failed_open_taken_on_the_codec_thread_does_not_join_itself() {
	type Open = std::pin::Pin<Box<dyn Future<Output = Result<Worker<(), ()>, Error>> + Send>>;
	let (open_tx, open_rx) = std_mpsc::channel::<Open>();
	let (taken_tx, taken_rx) = std_mpsc::channel();
	let mut open: Open = Box::pin(Worker::open("test-codec", Teardown::Join, move |ready, _| {
		let mut open = open_rx.recv().unwrap();
		ready.err(Error::UnsupportedCodec("test".to_owned()));
		let taken = open.as_mut().poll(&mut Context::from_waker(Waker::noop()));
		taken_tx.send(taken.map(Result::err)).unwrap();
	}));
	assert!(open.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
	open_tx.send(open).unwrap();

	let taken = taken_rx.recv().expect("the codec thread panicked");
	assert!(matches!(taken, Poll::Ready(Some(Error::UnsupportedCodec(_)))));
}

#[tokio::test]
async fn codec_thread_uses_the_callers_dispatcher() {
	use tracing::{dispatcher, subscriber::NoSubscriber};
	let subscriber = dispatcher::Dispatch::new(NoSubscriber::default());
	let _guard = dispatcher::set_default(&subscriber);
	let worker = Worker::<(), _>::open("test-codec", Teardown::Join, |ready, _| {
		assert!(ready.ok(dispatcher::get_default(Clone::clone)));
	})
	.await
	.unwrap();
	assert!(std::ptr::eq(
		subscriber.downcast_ref::<NoSubscriber>().unwrap(),
		worker.info.downcast_ref::<NoSubscriber>().unwrap()
	));
}
