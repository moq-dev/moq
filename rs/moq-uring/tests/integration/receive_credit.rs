//! Over the worker's QUIC path, incomplete frames hold the subscriber's connection
//! credit, and when they fill its window the subscriber stops the least urgent stream
//! and keeps going.
//!
//! The subscriber's connection window is far smaller than a moq session would allow,
//! which keeps the payloads small. Without recovery the high-priority frame never
//! arrives: the window is spent on a low-priority frame that can never complete. The
//! JavaScript arm serves WebTransport to a Bun publisher; it needs Bun and runs in the
//! interop workflow.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use crate::support::{self, listen, within, worker};

use bytes::Bytes;
use moq_net::{
	origin,
	track::{Range, Subscription},
};
use moq_uring::quic;

const ALPN: &str = "moq-lite-06";
/// The subscriber's connection receive window.
const WINDOW: usize = 256 * 1024;

/// The next frame's payload.
async fn next_frame(handle: &moq_uring::Handle, sub: &mut moq_net::track::Subscriber) -> Bytes {
	let mut group = within(handle, "a group", sub.recv_group())
		.await
		.expect("group")
		.expect("track ended");
	within(handle, "a frame", group.read_frame())
		.await
		.expect("frame")
		.expect("group ended")
		.payload
}

/// A Bun publisher (`test/receive-credit/sender.ts`) dials a WebTransport endpoint whose
/// connection window is [`WINDOW`] and holds an unsealed low-priority prefix in a frame
/// declared twice that size. The subscriber evicts it, a high-priority frame completes, and a
/// later low group arrives.
/// The worker speaks moq-lite only.
#[test]
#[ignore = "requires Bun; run by just test js-peers in the interop workflow"]
fn javascript_partial_frame_gives_way() {
	use std::io::Write;

	let Some(mut worker) = worker("receive credit") else {
		return;
	};
	let handle = worker.handle();

	let (sub_origin, sub_driver) = origin::Producer::new(origin::Config::default());
	let origins = std::thread::spawn(move || {
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("tokio runtime");
		rt.block_on(moq_net::clock::run(sub_driver));
	});

	let certs = support::certs().expect("certificates");
	let mut server = quic::server::Config::new(certs.server(&["h3"]));
	server.transport.limits.receive_window = std::num::NonZeroU64::new(WINDOW as u64);
	let endpoint = listen(&handle, server);

	let script =
		std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
			.join("../../test/receive-credit/sender.ts");
	let mut child = std::process::Command::new("bun")
		.arg(script)
		.arg(format!("https://{}/", endpoint.local_addr()))
		.arg(ALPN)
		.arg(&certs.cert)
		.arg(WINDOW.to_string())
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::inherit())
		.spawn()
		.expect("spawn bun");
	let mut commands = child.stdin.take().unwrap();
	// Waiting would block the worker, so a thread waits and reports back.
	let (exited, exit) = tokio::sync::oneshot::channel();
	let waiter = std::thread::spawn(move || {
		let _ = exited.send(child.wait());
	});

	let sub = sub_origin.clone();
	worker
		.block_on(async move {
			let conn = within(&handle, "the connection", endpoint.accept())
				.await
				.expect("accept");
			let request = within(&handle, "the CONNECT", quic::web::Request::accept(conn))
				.await
				.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(ALPN))
				.await
				.expect("respond");
			let (session, driver) = moq_net::Server::new()
				.with_subscriber(sub.clone())
				.accept(
					moq_net::clock::Instant::now(),
					moq_uring::transport::Local::new(session),
				)
				.await
				.expect("accept");
			let task_handle = handle.clone();
			handle.spawn(async move {
				let _ = task_handle.run(driver).await;
			});

			let consumer = sub.consume();
			let remote = within(
				&handle,
				"the broadcast",
				consumer.follow("room", None).unwrap().available(),
			)
			.await
			.expect("broadcast resolves")
			.expect("the first change is an identity");
			let subscribe = |name: &str, priority: i8| {
				let track = remote.track(name).expect("track");
				async move {
					track
						.subscribe(Subscription::default().with_ranges([Range::default().with_priority(priority)]))
						.await
						.expect("subscribe")
				}
			};
			let mut low = within(&handle, "the low subscription", subscribe("low", 1)).await;
			let mut high = within(&handle, "the high subscription", subscribe("high", 100)).await;

			// The sender holds back the rest, so no segment can seal and return this credit.
			commands.write_all(b"low\n").expect("command");
			let mut partial = within(&handle, "the low group", low.recv_group())
				.await
				.expect("group")
				.expect("track ended");
			let mut partial = within(&handle, "the low frame header", partial.next_frame())
				.await
				.expect("frame")
				.expect("group ended");
			let mut seen = 0;
			while seen < WINDOW * 3 / 4 {
				seen += within(&handle, "the partial payload", partial.read_chunk())
					.await
					.expect("chunk")
					.expect("frame ended")
					.len();
			}

			// Park the read before applying pressure so it sees the local eviction
			// before the publisher's lite-06 SUBSCRIBE_DROP can settle a refill as Old.
			let (stopped, ()) = tokio::join!(
				biased;
				within(&handle, "the low stop", partial.read_chunk()),
				async { commands.write_all(b"high\n").expect("command") },
			);
			let err = stopped.expect_err("the partial frame must be evicted");
			assert!(
				matches!(err, moq_net::Error::Stream(moq_net::StreamError::Evicted)),
				"{err}"
			);
			assert_eq!(next_frame(&handle, &mut high).await, vec![2u8; WINDOW / 2]);

			// The session survives, and the low track keeps delivering what fits.
			commands.write_all(b"after\n").expect("command");
			assert_eq!(next_frame(&handle, &mut low).await, &b"after"[..]);

			drop(commands);
			let status = within(&handle, "the sender to exit", exit)
				.await
				.expect("waiter")
				.expect("sender");
			assert!(status.success(), "JS sender failed");
			drop(session);
		})
		.expect("worker");

	waiter.join().expect("waiter");
	drop(worker);
	drop(sub_origin);
	origins.join().expect("origin driver");
}
