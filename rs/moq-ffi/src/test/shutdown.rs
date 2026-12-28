//! Draining sessions and the process-wide runtime.

use super::*;

/// Stopping the runtime is process-wide, so a shutdown scenario runs in a child test process.
///
/// Returns true in the child. In the parent, re-runs this binary filtered to `test` with a
/// marker set, judges its exit, and returns false.
fn shutdown_child(test: &str) -> bool {
	const MARKER: &str = "MOQ_FFI_TEST_SHUTDOWN_CHILD";
	if std::env::var_os(MARKER).is_some() {
		return true;
	}
	let status = std::process::Command::new(std::env::current_exe().unwrap())
		.args(["--exact", &format!("test::shutdown::{test}")])
		.env(MARKER, "1")
		.status()
		.expect("failed to spawn the child test process");
	assert!(status.success(), "child test process failed: {status}");
	false
}

/// The test host must drain the runtime even when the test never calls shutdown.
#[cfg(unix)]
#[test]
fn test_exit_drains_the_runtime() {
	if !shutdown_child("test_exit_drains_the_runtime") {
		return;
	}

	static TASK: std::sync::OnceLock<tokio::task::JoinHandle<()>> = std::sync::OnceLock::new();
	extern "C" fn check() {
		assert!(TASK.get().unwrap().is_finished(), "runtime still alive at exit");
	}

	// Exit handlers run in reverse order, so register the check before starting the runtime.
	// SAFETY: the callback and the task handle live for the rest of the process.
	assert_eq!(unsafe { libc::atexit(check) }, 0);
	crate::ffi::start_host_clock();
	TASK.set(crate::ffi::runtime().spawn(std::future::pending())).unwrap();
}

#[tokio::test]
async fn shutdown_cancels_and_drops_cleanly() {
	crate::ffi::start_host_clock();
	if !shutdown_child("shutdown_cancels_and_drops_cleanly") {
		return;
	}

	let server_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		origins: MoqSessionOrigins::Separate {
			publish: Some(server_origin.clone()),
			consume: None,
		},
		..Default::default()
	})
	.unwrap();
	let addr = kio::clock::timeout(TIMEOUT, server.listen())
		.await
		.expect("listen timed out")
		.expect("listen failed");

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server.accept().await.unwrap().expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("handshake failed")
	});

	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		origins: MoqSessionOrigins::Separate {
			publish: None,
			consume: Some(client_origin.clone()),
		},
		..Default::default()
	})
	.unwrap();
	let session = kio::clock::timeout(TIMEOUT, client.connect(format!("https://{addr}")))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	// A track with no frames, so the read parks on the runtime.
	let broadcast = create_announced(&server_origin, "hello");
	let track = broadcast.publish_track("data".into(), None).unwrap();
	let consumer = client_origin.consume();
	let bc = await_announced(&consumer, "hello").await;
	let subscriber = kio::clock::timeout(TIMEOUT, bc.subscribe_track("data".into(), None))
		.await
		.expect("subscribe timed out")
		.expect("subscribe failed");
	let parked = spawn_parked({
		let subscriber = subscriber.clone();
		async move { subscriber.read_frame().await }
	})
	.await;

	crate::moq_ffi_shutdown();
	// Idempotent: the thread is already gone.
	crate::moq_ffi_shutdown();

	// A synchronous call fails like the parked asynchronous ones, on a driver shutdown dropped
	// and on one created after it, which never ran.
	let late = MoqOriginProducer::new(MoqOriginConfig::default());
	let routed = server_origin
		.route("late".into(), MoqRouteOptions::default())
		.map(|_| ());
	let unrun = late.route("late".into(), MoqRouteOptions::default()).map(|_| ());
	assert!(
		matches!(routed, Err(MoqError::Cancelled)) && matches!(unrun, Err(MoqError::Cancelled)),
		"{routed:?} {unrun:?}"
	);

	let parked = kio::clock::timeout(TIMEOUT, parked)
		.await
		.expect("the parked read never resolved")
		.expect("the read task panicked");
	assert!(matches!(parked, Err(MoqError::Cancelled)));
	assert!(matches!(subscriber.read_frame().await, Err(MoqError::Cancelled)));
	let closed = session.closed().await;
	assert!(matches!(closed, Err(MoqError::Cancelled)), "{closed:?}");

	// The interpreter frees these in an arbitrary order during finalization. The session's
	// transport close spawns onto the dead runtime, which must be dropped rather than a panic.
	drop(track);
	drop(broadcast);
	drop(subscriber);
	drop(bc);
	drop(consumer);
	drop(session);
	drop(server_session);
	drop(client);
	drop(server);
	drop(client_origin);
	drop(server_origin);
}

/// A `Task::run` polled in place on a host thread must finish its poll before shutdown stops
/// the drivers: a tokio timer polled after its driver is gone panics.
#[test]
fn shutdown_waits_for_an_in_place_poll() {
	if !shutdown_child("shutdown_waits_for_an_in_place_poll") {
		return;
	}

	crate::ffi::start_host_clock();
	let (entered, entered_rx) = std::sync::mpsc::channel();
	let (release, release_rx) = std::sync::mpsc::channel::<()>();
	let poller = std::thread::spawn(move || -> Result<(), MoqError> {
		let task = crate::ffi::Task::new(());
		let run = task.run(|_| async move {
			entered.send(()).unwrap();
			// Holds this poll open while shutdown starts on another thread.
			release_rx.recv().unwrap();
			// Arms a timer on tokio's host driver, which shutdown must not stop under this poll.
			// The clock never reaches its last instant, so only the shutdown finishes this call.
			kio::clock::sleep_until(kio::clock::now().saturating_add(Duration::MAX)).await;
			unreachable!("the clock reached its last instant")
		});
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(run)
	});
	entered_rx.recv().unwrap();

	let shutdown = std::thread::spawn(|| crate::moq_ffi_shutdown());

	// A fresh call resolves `Cancelled` on its first poll once shutdown has begun.
	let probe = crate::ffi::Task::new(());
	loop {
		let mut call = std::pin::pin!(probe.run(|_| std::future::pending::<Result<(), MoqError>>()));
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		match call.as_mut().poll(&mut cx) {
			std::task::Poll::Ready(result) => {
				assert!(matches!(result, Err(MoqError::Cancelled)), "{result:?}");
				break;
			}
			std::task::Poll::Pending => std::thread::yield_now(),
		}
	}

	// Shutdown has begun: the held poll now polls its timer.
	release.send(()).unwrap();
	let result = poller.join().expect("the in-place poll panicked");
	assert!(matches!(result, Err(MoqError::Cancelled)), "{result:?}");
	shutdown.join().unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_without_waiter_survives_session_disposal() {
	let (publisher, subscriber) = memory_pair("moq-lite-07").await;
	let broadcast = create_announced(&publisher.publish(), "tail");
	let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
	let remote = await_announced(&subscriber.consume(), "tail").await;
	let reader = remote.subscribe_track("data".into(), None).await.unwrap();
	shutdown_ready(&track, &reader).await;
	let group = track
		.append_group(MoqFrame {
			timestamp: us(1),
			payload: vec![42; 64 * 1024],
		})
		.unwrap();
	group.finish().unwrap();
	track.finish().unwrap();
	// The foreign caller neither polls the result nor retains the session handle.
	publisher.shutdown();
	drop(publisher);
	let frame = reader.read_frame().await.expect("finished tail").expect("last frame");
	assert_eq!(frame.payload, vec![42; 64 * 1024]);
	assert!(reader.read_frame().await.expect("clean end").is_none());
	subscriber.cancel(0);
}

#[tokio::test(start_paused = true)]
async fn shutdown_failure_survives_a_discarded_waiter() {
	let (publisher, subscriber) = memory_pair("moq-lite-07").await;
	let broadcast = create_announced(&publisher.publish(), "live");
	let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
	let remote = await_announced(&subscriber.consume(), "live").await;
	let reader = remote.subscribe_track("data".into(), None).await.unwrap();
	shutdown_ready(&track, &reader).await;
	publisher.shutdown();
	publisher.shutdown();
	let mut waiter = Box::pin(publisher.closed());
	assert!(
		waiter
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_pending()
	);
	drop(waiter);
	for _ in 0..2 {
		let error = publisher.closed().await.expect_err("unfinished track must time out");
		assert!(matches!(error, MoqError::Protocol { details } if details.kind == MoqProtocolKind::DeliveryTimeout));
	}
	subscriber.cancel(0);
}

/// A track's reader sees `Closed` when the session under it closes, whichever side closed it.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_its_tracks_as_closed() {
	for version in ["moq-lite-07", "moq-transport-18"] {
		for publisher_closes in [false, true] {
			let (publisher, subscriber) = memory_pair(version).await;
			let broadcast = create_announced(&publisher.publish(), "live");
			let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
			let remote = await_announced(&subscriber.consume(), "live").await;
			let reader = remote.subscribe_track("data".into(), None).await.unwrap();
			shutdown_ready(&track, &reader).await;
			match publisher_closes {
				true => publisher.cancel(0),
				false => subscriber.cancel(0),
			}
			let Err(error) = reader.read_frame().await else {
				panic!("{version}: the track outlived its session");
			};
			assert!(
				matches!(error, MoqError::Closed),
				"{version}, publisher_closes={publisher_closes}: {error:?}"
			);
		}
	}
}

/// An accepted session's grant watch ends as a shutdown when the session closes cleanly,
/// whichever side closed it.
#[tokio::test(start_paused = true)]
async fn a_clean_close_ends_the_grant_watch_as_a_shutdown() {
	for closes_watched in [false, true] {
		let (a, b) = memory_pair("moq-lite-07").await;
		let grants = a.grants();
		// The watch reports whatever the session grants first, then ends with the session.
		let ended = tokio::spawn(async move {
			loop {
				if let Err(error) = grants.changed().await {
					return error;
				}
			}
		});
		tokio::task::yield_now().await;
		match closes_watched {
			true => a.cancel(0),
			false => b.cancel(0),
		}
		let error = kio::clock::timeout(TIMEOUT, ended)
			.await
			.expect("the watch ends")
			.unwrap();
		assert!(error.is_shutdown(), "closes_watched={closes_watched}: {error:?}");
	}
}

/// A group read cut by a clean session close is a shutdown too, whichever side closed it.
#[tokio::test(start_paused = true)]
async fn a_closed_session_ends_an_open_group_as_a_shutdown() {
	for version in ["moq-lite-07", "moq-transport-18"] {
		for publisher_closes in [false, true] {
			let (publisher, subscriber) = memory_pair(version).await;
			let broadcast = create_announced(&publisher.publish(), "live");
			let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
			let remote = await_announced(&subscriber.consume(), "live").await;
			let reader = remote.subscribe_track("data".into(), None).await.unwrap();
			let open = track
				.append_group(MoqFrame {
					timestamp: us(1_000),
					payload: b"first".to_vec(),
				})
				.unwrap();
			let group = kio::clock::timeout(TIMEOUT, reader.recv_group())
				.await
				.expect("the open group arrives")
				.expect("recv_group")
				.expect("a group");
			let first = kio::clock::timeout(TIMEOUT, group.read_frame())
				.await
				.expect("first frame")
				.expect("read")
				.expect("frame");
			assert_eq!(first.payload, b"first");
			match publisher_closes {
				true => publisher.cancel(0),
				false => subscriber.cancel(0),
			}
			let read = kio::clock::timeout(TIMEOUT, group.read_frame())
				.await
				.expect("the read ends");
			let Err(error) = read else {
				panic!("{version}: the open group outlived its session");
			};
			assert!(
				error.is_shutdown(),
				"{version}, publisher_closes={publisher_closes}: {error:?}"
			);
			drop(open);
		}
	}
}

/// Real sockets exercise the FFI runtime and both accepted/client session handles.
async fn shutdown_pair() -> (Arc<MoqServer>, Arc<MoqSession>, Arc<MoqSession>) {
	session_pair("moq-lite-07").await
}

/// TRACK_INFO holds demand before SUBSCRIBE; receiving a frame proves live delivery started.
async fn shutdown_ready(track: &MoqTrackProducer, reader: &MoqTrackConsumer) {
	let group = track
		.append_group(MoqFrame {
			timestamp: us(0),
			payload: b"ready".to_vec(),
		})
		.unwrap();
	group.finish().unwrap();
	let ready = kio::clock::timeout(TIMEOUT, reader.read_frame())
		.await
		.expect("subscription ready")
		.expect("priming read")
		.expect("priming frame");
	assert_eq!(ready.payload, b"ready");
}

#[tokio::test]
async fn shutdown_delivers_the_finished_track() {
	for client_publishes in [false, true] {
		let (server, client, accepted) = kio::clock::timeout(TIMEOUT, shutdown_pair()).await.expect("pair");
		let (publisher, subscriber) = if client_publishes {
			(&client, &accepted)
		} else {
			(&accepted, &client)
		};
		let broadcast = create_announced(&publisher.publish(), "tail");
		let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
		let remote = await_announced(&subscriber.consume(), "tail").await;
		let reader = kio::clock::timeout(TIMEOUT, remote.subscribe_track("data".into(), None))
			.await
			.expect("subscribe")
			.unwrap();
		shutdown_ready(&track, &reader).await;
		let receiving = tokio::spawn(async move {
			let frame = reader.read_frame().await?;
			let end = reader.read_frame().await?;
			Ok::<_, MoqError>((frame, end))
		});
		let closing = publisher.clone();
		kio::clock::timeout(
			TIMEOUT,
			crate::ffi::run(async move {
				let group = track.append_group(MoqFrame {
					timestamp: us(1),
					payload: b"last".to_vec(),
				})?;
				group.finish()?;
				track.finish()?;
				closing.shutdown();
				closing.closed().await?;
				Ok::<(), MoqError>(())
			}),
		)
		.await
		.expect("shutdown")
		.unwrap();
		let (frame, end) = kio::clock::timeout(TIMEOUT, receiving)
			.await
			.expect("read")
			.unwrap()
			.unwrap_or_else(|err| panic!("client_publishes={client_publishes}: tail/end: {err:?}"));
		assert_eq!(frame.unwrap().payload, b"last");
		assert!(end.is_none());
		client.cancel(0);
		accepted.cancel(0);
		server.cancel();
	}
}

#[tokio::test]
async fn shutdown_times_out_on_an_unfinished_track() {
	for client_publishes in [false, true] {
		let (server, client, accepted) = kio::clock::timeout(TIMEOUT, shutdown_pair()).await.expect("pair");
		let (publisher, subscriber) = if client_publishes {
			(&client, &accepted)
		} else {
			(&accepted, &client)
		};
		let broadcast = create_announced(&publisher.publish(), "live");
		let track = broadcast.publish_track("data".into(), Some(timed_info())).unwrap();
		let remote = await_announced(&subscriber.consume(), "live").await;
		let reader = kio::clock::timeout(TIMEOUT, remote.subscribe_track("data".into(), None))
			.await
			.expect("subscribe")
			.unwrap();
		shutdown_ready(&track, &reader).await;
		let receiving = tokio::spawn(async move { reader.read_frame().await });
		let start = kio::clock::Instant::now();
		let mut closed = Box::pin(publisher.closed());
		assert!(
			closed
				.as_mut()
				.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
				.is_pending()
		);
		publisher.shutdown();
		let err = kio::clock::timeout(TIMEOUT, closed)
			.await
			.expect("shutdown")
			.expect_err("unfinished track must time out");
		// The FFI runtime owns real sockets and cannot share a paused test clock.
		// A lower bound still rejects an immediate bail without depending on scheduler latency.
		assert!(
			start.elapsed() >= Duration::from_secs(1),
			"gave up draining after {:?}",
			start.elapsed()
		);
		assert!(
			matches!(err, MoqError::Protocol { details } if details.kind == crate::error::MoqProtocolKind::DeliveryTimeout)
		);
		let _ = kio::clock::timeout(TIMEOUT, receiving).await.unwrap().unwrap();
		client.cancel(0);
		accepted.cancel(0);
		server.cancel();
	}
}

/// A poll in flight when shutdown starts finishes before shutdown returns, a call parked
/// across it resolves `Cancelled`, and so does every later call.
#[test]
fn shutdown_waits_for_a_polled_call() {
	if !shutdown_child("shutdown_waits_for_a_polled_call") {
		return;
	}

	let polled = Arc::new(crate::ffi::Polled::new(()));
	let block_on = |future: std::pin::Pin<Box<dyn Future<Output = Result<u8, MoqError>> + Send>>| {
		std::thread::spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.build()
				.unwrap()
				.block_on(future)
		})
	};

	// Parked with no item coming: only the shutdown can end it.
	let parked = block_on(Box::pin({
		let polled = polled.clone();
		async move { polled.wait(|_, _| std::task::Poll::Pending).await }
	}));

	let (entered, entered_rx) = std::sync::mpsc::channel();
	let (release, release_rx) = std::sync::mpsc::channel::<()>();
	let holding = block_on(Box::pin({
		let polled = polled.clone();
		async move {
			polled
				.wait(move |_, _| {
					entered.send(()).unwrap();
					// Holds this poll open while shutdown starts on another thread.
					release_rx.recv().unwrap();
					std::task::Poll::Ready(Ok(7))
				})
				.await
		}
	}));
	entered_rx.recv().unwrap();

	let shutdown = std::thread::spawn(|| crate::moq_ffi_shutdown());

	// A fresh call resolves `Cancelled` on its first poll once shutdown has begun. On another
	// handle, since the held poll holds this one's state.
	let probe = crate::ffi::Polled::new(());
	loop {
		let mut call = std::pin::pin!(probe.wait(|_, _| std::task::Poll::Ready(Ok(0u8))));
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		match call.as_mut().poll(&mut cx) {
			std::task::Poll::Ready(Err(MoqError::Cancelled)) => break,
			std::task::Poll::Ready(result) => assert!(matches!(result, Ok(0)), "{result:?}"),
			std::task::Poll::Pending => unreachable!("the call is ready or cancelled"),
		}
		std::thread::yield_now();
	}
	assert!(!shutdown.is_finished(), "shutdown returned with a poll in flight");

	release.send(()).unwrap();
	// It began before the shutdown, so it delivers; the shutdown waited for it.
	assert!(matches!(holding.join().unwrap(), Ok(7)));
	shutdown.join().unwrap();
	let parked = parked.join().unwrap();
	assert!(matches!(parked, Err(MoqError::Cancelled)), "{parked:?}");
}

/// A drain requested after `cancel` reports the cancel, however far the abort got first.
#[tokio::test]
async fn shutdown_after_cancel_reports_the_cancel() {
	crate::ffi::start_host_clock();
	let server = MoqServer::new(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		tls: localhost_tls(),
		..Default::default()
	})
	.unwrap();
	let addr = server.listen().await.expect("listen failed");
	let url = format!("https://{addr}");
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		..Default::default()
	})
	.unwrap();

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("accept failed")
	});
	let session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");
	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	let client_code = 0;
	let server_code = 7;
	session.cancel(client_code);
	server_session.cancel(server_code);
	for session in [&session, &server_session] {
		session.shutdown();
	}
	for _ in 0..2 {
		let closed = kio::clock::timeout(TIMEOUT, session.closed())
			.await
			.expect("closed timed out");
		// Code 0 is a clean close, which reads as `Closed`, a shutdown.
		assert!(matches!(closed, Err(MoqError::Closed)), "{closed:?}");
		let closed = kio::clock::timeout(TIMEOUT, server_session.closed())
			.await
			.expect("closed timed out");
		assert!(
			matches!(&closed, Err(MoqError::Protocol { details }) if details.code == server_code),
			"{closed:?}"
		);
	}
	server.cancel();
}
