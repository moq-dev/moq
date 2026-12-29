//! Listening, accepting, and cancelling a server.

use super::*;

/// Wait until an `accept` is parked on `server`'s queue.
async fn wait_until_accepting(server: &MoqServer) {
	kio::clock::timeout(TIMEOUT, async {
		while !server.accepting() {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("timed out waiting for accept to park");
}

#[tokio::test]
async fn server_cert_fingerprints_available_after_listen() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let fps = server.cert_fingerprints();
	assert_eq!(fps.len(), 1, "one generated cert => one fingerprint");
	assert_eq!(fps[0].len(), 64, "fingerprint should be hex SHA-256");
	assert!(fps[0].chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn server_cert_fingerprints_remain_available_after_cancel() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let before = server.cert_fingerprints();
	server.cancel();
	assert_eq!(server.cert_fingerprints(), before);
}

/// Cancelling a listening server releases its socket before returning.
#[tokio::test]
async fn server_cancel_releases_the_bound_port() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();
	let accepting = server.clone();
	let accept = tokio::spawn(async move { accepting.accept().await });
	wait_until_accepting(&server).await;
	server.cancel();
	std::net::UdpSocket::bind(&addr).expect("cancel should release the socket before it returns");
	let rebound = MoqServer::listen(MoqServerConfig {
		bind: Some(addr.clone()),
		..localhost_server()
	})
	.await
	.expect("the port should rebind immediately");
	let accept = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept task timed out")
		.expect("accept task panicked");
	assert!(matches!(accept, Err(MoqError::Cancelled)));
	rebound.cancel();
}

#[tokio::test]
async fn server_drop_releases_the_bound_port() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();
	drop(server);
	let rebound = kio::clock::timeout(
		TIMEOUT,
		MoqServer::listen(MoqServerConfig {
			bind: Some(addr.clone()),
			..localhost_server()
		}),
	)
	.await
	.expect("listen timed out")
	.expect("dropping a server should release its socket");
	assert_eq!(rebound.local_addr(), addr);
	rebound.cancel();
}

#[tokio::test]
async fn abandoned_bind_settlement_is_scoped_to_the_requested_port() {
	crate::ffi::start_host_clock();
	let port_a = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let port_b = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let (release, abandoned) = tokio::sync::oneshot::channel();
	record_abandoned(port_a, abandoned);

	let other = kio::clock::timeout(
		TIMEOUT,
		MoqServer::listen(MoqServerConfig {
			bind: Some(format!("127.0.0.1:{port_b}")),
			..localhost_server()
		}),
	)
	.await
	.expect("an unrelated port should not wait for the abandoned bind")
	.expect("the unrelated port should bind");
	let ephemeral = kio::clock::timeout(
		TIMEOUT,
		MoqServer::listen(MoqServerConfig {
			bind: Some("127.0.0.1:0".into()),
			..localhost_server()
		}),
	)
	.await
	.expect("an ephemeral port should not wait for the abandoned bind")
	.expect("the ephemeral port should bind");

	release.send(()).unwrap();
	settle_abandoned_binds(port_a).await;
	other.cancel();
	ephemeral.cancel();
}

#[tokio::test]
async fn concurrent_same_port_settlement_waits_for_shutdown() {
	crate::ffi::start_host_clock();
	let port = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let (release, abandoned) = tokio::sync::oneshot::channel();
	record_abandoned(port, abandoned);
	let first = tokio::spawn(settle_abandoned_binds(port));
	tokio::task::yield_now().await;
	let second = tokio::spawn(settle_abandoned_binds(port));
	tokio::task::yield_now().await;
	assert!(!second.is_finished(), "same-port settlement must wait for shutdown");
	release.send(()).unwrap();
	first.await.unwrap();
	second.await.unwrap();
}

#[tokio::test]
async fn abandoned_bind_settlement_is_shared_by_overlapping_addresses() {
	crate::ffi::start_host_clock();
	let port = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let ipv6 = match MoqServer::listen(MoqServerConfig {
		bind: Some(format!("[::]:{port}")),
		..localhost_server()
	})
	.await
	{
		Ok(server) => server,
		Err(_) => return,
	};
	drop(ipv6);

	let ipv4 = kio::clock::timeout(
		TIMEOUT,
		MoqServer::listen(MoqServerConfig {
			bind: Some(format!("127.0.0.1:{port}")),
			..localhost_server()
		}),
	)
	.await
	.expect("the overlapping address should not wait forever")
	.expect("the overlapping address should rebind after shutdown");
	ipv4.cancel();
}

#[tokio::test]
async fn completed_abandoned_bind_receivers_are_pruned() {
	crate::ffi::start_host_clock();
	let port = std::net::UdpSocket::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	for _ in 0..32 {
		let (release, abandoned) = tokio::sync::oneshot::channel();
		drop(release);
		record_abandoned(port, abandoned);
	}
	settle_abandoned_binds(port).await;
	assert_eq!(
		abandoned_bind_count(port),
		0,
		"completed receivers should not retain an abandoned-bind bucket"
	);
}

#[tokio::test]
async fn completed_receivers_are_pruned_across_all_ports() {
	crate::ffi::start_host_clock();
	let port_a = 1;
	let port_b = 2;
	let (release_a, abandoned_a) = tokio::sync::oneshot::channel();
	let (release_b, abandoned_b) = tokio::sync::oneshot::channel();
	record_abandoned(port_a, abandoned_a);
	record_abandoned(port_b, abandoned_b);
	drop(release_a);
	drop(release_b);
	prune_all_abandoned();
	assert_eq!(abandoned_bind_count(port_a), 0);
	assert_eq!(abandoned_bind_count(port_b), 0);
}

/// Dropping a constructor mid-bind leaves no listener stranded and the next constructor waits
/// for the abandoned accept loop to release its socket before rebinding the same port.
#[tokio::test]
async fn server_listen_dropped_mid_start_rebinds_immediately() {
	crate::ffi::start_host_clock();
	let addr = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
	let config = MoqServerConfig {
		bind: Some(addr.to_string()),
		..localhost_server()
	};
	let mut listen = Box::pin(MoqServer::listen(config.clone()));
	let _ = listen
		.as_mut()
		.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
	drop(listen);
	// A retry that is itself cancelled while settling must leave the shutdown receipt for
	// the next retry, so it cannot expose the previous listener's still-closing socket.
	let mut settling = Box::pin(MoqServer::listen(config.clone()));
	let _ = settling
		.as_mut()
		.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
	drop(settling);
	let rebound = kio::clock::timeout(TIMEOUT, MoqServer::listen(config))
		.await
		.expect("listen timed out")
		.expect("the dropped listen should release its socket");
	assert_eq!(rebound.local_addr(), addr.to_string());
	rebound.cancel();
}

/// A cancelled server lets go of its configured origins, though its handle lives on.
#[tokio::test]
async fn server_cancel_releases_its_origins() {
	crate::ffi::start_host_clock();
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		origins: MoqSessionOrigins::Shared { origin: origin.clone() },
		..localhost_server()
	})
	.await
	.unwrap();

	assert!(Arc::strong_count(&origin) > 1);

	// Parked, then left unpolled, as a foreign cancel leaves it until `rust_future_free`.
	let mut accept = Box::pin(server.accept());
	let waker = std::task::Waker::noop();
	assert!(
		accept
			.as_mut()
			.poll(&mut std::task::Context::from_waker(waker))
			.is_pending()
	);

	server.cancel();
	assert_eq!(
		Arc::strong_count(&origin),
		1,
		"the cancelled server still holds the origin"
	);
	drop(accept);
}

/// A failed constructor does not poison a later bind once the address frees up.
#[tokio::test]
async fn server_listen_retries_after_a_failed_bind() {
	crate::ffi::start_host_clock();
	let config = |bind: String| MoqServerConfig {
		bind: Some(bind),
		..localhost_server()
	};
	let holder = MoqServer::listen(config("127.0.0.1:0".into())).await.unwrap();
	let addr = holder.local_addr();

	assert!(matches!(
		MoqServer::listen(config(addr.clone())).await,
		Err(MoqError::Bind { .. })
	));

	holder.cancel();
	let server = MoqServer::listen(config(addr.clone()))
		.await
		.expect("the retry should bind");
	assert_eq!(server.local_addr(), addr);
	server.cancel();
}

/// A foreign cancel only stops polling an accept; uniffi drops it later, at `rust_future_free`.
/// Until then the cancelled accept must not take the session the next accept is waiting for.
#[tokio::test]
async fn server_accept_cancelled_before_free_leaves_the_session() {
	crate::ffi::start_host_clock();
	struct Woken(tokio::sync::Notify);
	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.notify_one();
		}
	}

	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();

	// Poll once, then stop without dropping, which is all `rust_future_cancel` does.
	let woken = Arc::new(Woken(tokio::sync::Notify::new()));
	let waker = std::task::Waker::from(woken.clone());
	let mut cancelled = Box::pin(server.accept());
	assert!(
		cancelled
			.as_mut()
			.poll(&mut std::task::Context::from_waker(&waker))
			.is_pending()
	);

	// Dial once: a redial would hand the next accept a fresh session and hide the lost one.
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();
	let connect = tokio::spawn(async move { client.connect(format!("https://{addr}")).await });

	// The wake means the session is ready for the cancelled accept, wherever it now sits.
	kio::clock::timeout(TIMEOUT, woken.0.notified())
		.await
		.expect("the session never reached the cancelled accept");
	drop(cancelled);

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("the cancelled accept took the session")
		.expect("accept errored")
		.expect("accept returned None");
	let server_session = request
		.accept(MoqSessionOrigins::default())
		.await
		.expect("accept the session");
	let _client_session = kio::clock::timeout(TIMEOUT, connect)
		.await
		.expect("connect timed out")
		.expect("connect task panicked")
		.expect("connect failed");

	server_session.cancel(0);
	server.cancel();
}

/// An accept queued behind a foreign-cancelled one, which keeps the queue until freed, still
/// resolves on `cancel`.
#[tokio::test]
async fn server_cancel_wakes_an_accept_queued_behind_an_unfreed_one() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();

	// Parked, then left unpolled, as a foreign cancel leaves it until `rust_future_free`.
	let mut unfreed = Box::pin(server.accept());
	let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
	assert!(unfreed.as_mut().poll(&mut cx).is_pending());

	let queued = server.clone();
	let queued = tokio::spawn(async move { queued.accept().await });
	tokio::task::yield_now().await;

	server.cancel();
	let queued = kio::clock::timeout(TIMEOUT, queued)
		.await
		.expect("the queued accept never saw the cancel")
		.expect("accept task panicked");
	assert!(matches!(queued, Err(MoqError::Cancelled)));
	drop(unfreed);
}

#[tokio::test]
async fn request_double_respond_returns_already_responded() {
	crate::ffi::start_host_clock();
	use crate::error::MoqError;

	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();

	let url = format!("https://{addr}");
	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");

		// Accept once, then try a second response. It must error.
		let session = request
			.accept(MoqSessionOrigins::default())
			.await
			.expect("first ok succeeds");
		let second_ok = request.accept(MoqSessionOrigins::default()).await;
		assert!(
			matches!(second_ok, Err(MoqError::AlreadyResponded)),
			"second ok() must fail"
		);
		let second_close = request.reject(403).await;
		assert!(
			matches!(second_close, Err(MoqError::AlreadyResponded)),
			"close after ok must fail"
		);
		session
	});

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		..Default::default()
	})
	.unwrap();
	let _session = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	server_session.cancel(0);
	server.cancel();
}

#[tokio::test]
async fn request_per_session_publish_override() {
	crate::ffi::start_host_clock();
	// The server's publish origin is empty; a per-request override is used instead.
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();

	let addr = server.local_addr();
	let url = format!("https://{addr}");

	let override_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let override_for_task = override_origin.clone();

	let accept_server = server.clone();
	let accept = tokio::spawn(async move {
		let request = accept_server
			.accept()
			.await
			.expect("accept errored")
			.expect("accept returned None");
		// Override publish on a per-request basis.
		request
			.accept(MoqSessionOrigins::Separate {
				publish: Some(override_for_task),
				consume: None,
			})
			.await
			.expect("ok succeeds")
	});

	let client_origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		origins: MoqSessionOrigins::Separate {
			publish: None,
			consume: Some(client_origin.clone()),
		},
		..Default::default()
	})
	.unwrap();
	let cs = kio::clock::timeout(TIMEOUT, client.connect(url))
		.await
		.expect("connect timed out")
		.expect("connect failed");

	let server_session = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept timed out")
		.expect("accept task panicked");

	// Publishing on the override origin must reach the client.
	let broadcast = create_announced(&override_origin, "override-only");

	let consumer = client_origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;
	assert_eq!(announcement.prefix, "override-only");

	broadcast.close().unwrap();
	cs.cancel(0);
	server_session.cancel(0);
	server.cancel();
}

#[tokio::test]
async fn server_cert_fingerprints_during_accept_and_cancelled_after() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();

	server.cert_fingerprints();

	let accepting = server.clone();
	let accept = tokio::spawn(async move { accepting.accept().await });

	wait_until_accepting(&server).await;
	server.cert_fingerprints();

	server.cancel();
	assert!(!server.cert_fingerprints().is_empty());

	let accept_err = kio::clock::timeout(TIMEOUT, accept)
		.await
		.expect("accept task timed out")
		.expect("accept task panicked");
	assert!(matches!(accept_err, Err(MoqError::Cancelled)));
}

// Queue accept behind another operation so the origin arguments must survive the
// caller releasing its handles before the handshake starts on the FFI runtime.
#[tokio::test]
async fn request_accept_inherits_overrides_and_captures_origins() {
	crate::ffi::start_host_clock();
	for (override_publish, override_consume) in [(false, false), (true, false), (false, true), (true, true)] {
		let default_publish = MoqOriginProducer::new(MoqOriginConfig::default());
		let default_consume = MoqOriginProducer::new(MoqOriginConfig::default());
		let fresh = MoqOriginProducer::new(MoqOriginConfig::default());
		let publish = override_publish.then(|| fresh.clone());
		let consume = override_consume.then(|| fresh.clone());
		let expected_publish = publish.as_ref().unwrap_or(&default_publish).inner().node();
		let expected_consume = consume.as_ref().unwrap_or(&default_consume).consume();
		let captured = Arc::downgrade(&fresh);
		let server = MoqServer::listen(MoqServerConfig {
			bind: Some("127.0.0.1:0".into()),
			origins: MoqSessionOrigins::Separate {
				publish: Some(default_publish),
				consume: Some(default_consume),
			},
			..localhost_server()
		})
		.await
		.unwrap();
		let addr = server.local_addr();
		let client = MoqClient::new(MoqClientConfig {
			tls: insecure_tls(),
			bind: Some("127.0.0.1:0".into()),
			mode: crate::session::MoqReconnectMode::Once,
			..Default::default()
		})
		.unwrap();
		let connecting = client.clone();
		let connect = tokio::spawn(async move { connecting.connect(format!("https://{addr}")).await });
		let request = kio::clock::timeout(TIMEOUT, server.accept())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let (held_tx, held_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel();
		let holding = request.clone();
		let hold = tokio::spawn(async move {
			holding
				.hold_lock(|| async move {
					let _ = held_tx.send(());
					let _ = release_rx.await;
				})
				.await
		});
		kio::clock::timeout(TIMEOUT, held_rx).await.unwrap().unwrap();
		let accepting = request.clone();
		let accept =
			spawn_parked(async move { accepting.accept(MoqSessionOrigins::Separate { publish, consume }).await }).await;
		drop(fresh);
		if override_publish || override_consume {
			assert!(
				captured.upgrade().is_some(),
				"accept must own the origin arguments while queued"
			);
		}
		release_tx.send(()).unwrap();
		kio::clock::timeout(TIMEOUT, hold).await.unwrap().unwrap().unwrap();
		let session = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap().unwrap();
		let client_session = kio::clock::timeout(TIMEOUT, connect).await.unwrap().unwrap().unwrap();
		assert_eq!(session.publish().inner().node(), expected_publish);

		// Incoming broadcasts reach the selected consume origin, independently
		// of which publish side was selected.
		let announced = expected_consume.announced(MoqAnnounceConfig::default()).unwrap();
		let broadcast = create_announced(&client_session.publish(), "incoming");
		assert_eq!(next_announced(&announced).await.prefix, "incoming");
		if override_publish && override_consume {
			// Both explicit arguments referred to one fresh origin, so the
			// publish handle must see broadcasts arriving on the consume side.
			let shared = session
				.publish()
				.consume()
				.announced(MoqAnnounceConfig::default())
				.unwrap();
			assert_eq!(next_announced(&shared).await.prefix, "incoming");
		}
		assert!(matches!(
			request.accept(MoqSessionOrigins::default()).await,
			Err(MoqError::AlreadyResponded)
		));
		broadcast.close().unwrap();
		client_session.cancel(0);
		session.cancel(0);
		server.cancel();
	}
}

#[tokio::test]
async fn request_accept_cancelled_after_cancel() {
	crate::ffi::start_host_clock();
	let server = MoqServer::listen(MoqServerConfig {
		bind: Some("127.0.0.1:0".into()),
		..localhost_server()
	})
	.await
	.unwrap();
	let addr = server.local_addr();

	let client = MoqClient::new(MoqClientConfig {
		tls: insecure_tls(),
		bind: Some("127.0.0.1:0".into()),
		mode: crate::session::MoqReconnectMode::Once,
		..Default::default()
	})
	.unwrap();

	let connecting = client.clone();
	let connect = tokio::spawn(async move { connecting.connect(format!("https://{addr}")).await });

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("accept timed out")
		.expect("accept errored")
		.expect("accept returned None");

	let (held_tx, held_rx) = tokio::sync::oneshot::channel();
	let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
	let holding = request.clone();
	let hold = tokio::spawn(async move {
		holding
			.hold_lock(|| async move {
				let _ = held_tx.send(());
				let _ = release_rx.await;
			})
			.await
	});
	kio::clock::timeout(TIMEOUT, held_rx).await.unwrap().unwrap();
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let captured = Arc::downgrade(&origin);
	let accepting = request.clone();
	let accept = spawn_parked(async move {
		accepting
			.accept(MoqSessionOrigins::Separate {
				publish: Some(origin),
				consume: None,
			})
			.await
	})
	.await;
	assert!(captured.upgrade().is_some());

	request.cancel();
	assert!(matches!(
		request.accept(MoqSessionOrigins::default()).await,
		Err(MoqError::Cancelled)
	));
	assert!(matches!(request.reject(403).await, Err(MoqError::Cancelled)));

	let result = kio::clock::timeout(TIMEOUT, accept).await.unwrap().unwrap();
	assert!(matches!(result, Err(MoqError::Cancelled)));
	let result = kio::clock::timeout(TIMEOUT, hold).await.unwrap().unwrap();
	assert!(matches!(result, Err(MoqError::Cancelled)));
	assert!(
		captured.upgrade().is_none(),
		"cancel must release the queued origin arguments"
	);

	client.cancel();
	let _ = kio::clock::timeout(TIMEOUT, connect).await;
	server.cancel();
}
