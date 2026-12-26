//! The PR-4 milestone: a real moq-lite session over the worker's QUIC path.
//!
//! A publisher and a subscriber session run on one worker (two sockets, two
//! [`moq_uring::quic::Connection`]s over loopback), negotiated end to end by
//! `moq_net::Server::accept` / `Client::connect`, with a broadcast,
//! a track, and a frame flowing through the model.
//!
//! Origin drivers run through Tokio's explicit-time adapter while session
//! drivers use the worker's clock and timer.

#![cfg(feature = "quic")]

use crate::support::{dial_config, listen, server_config, socket, worker};
use moq_net::frame::Frame;

use moq_net::origin;
use moq_uring::quic;

const ALPN: &str = "moq-lite-05";
const PAYLOAD: &[u8] = b"hello over io_uring";

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Two clients handshake and run moq-lite sessions against one server
/// socket: the endpoint demuxes them by connection id, which is the relay
/// shape (one socket per worker, every session on it).
#[test]
fn two_lite_sessions_share_the_server_socket() {
	let Some(mut worker) = worker("session") else { return };
	let handle = worker.handle();

	let (pub_origin, pub_driver) = origin::Producer::new(origin::Config::default());
	let (sub_a, sub_a_driver) = origin::Producer::new(origin::Config::default());
	let (sub_b, sub_b_driver) = origin::Producer::new(origin::Config::default());
	let origins = std::thread::spawn(move || {
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("tokio runtime");
		rt.block_on(async move {
			tokio::join!(
				moq_net::clock::run(pub_driver),
				moq_net::clock::run(sub_a_driver),
				moq_net::clock::run(sub_b_driver),
			);
		});
	});

	let broadcast = pub_origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("data", timed())
		.expect("create track");
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			PAYLOAD,
		))
		.expect("append group");
	group.finish().expect("finish group");

	let server_config = server_config(ALPN);

	let endpoint = listen(&handle, server_config);
	let server_addr = endpoint.local_addr();

	// The listener: every accepted connection becomes a publisher session.
	let server_handle = handle.clone();
	handle.spawn(async move {
		while let Ok(conn) = endpoint.accept().await {
			let pub_origin = pub_origin.clone();
			let session_handle = server_handle.clone();
			server_handle.spawn(async move {
				let (session, driver) = moq_net::Server::new()
					.with_publisher(&pub_origin)
					.accept(
						moq_net::clock::Instant::now(),
						moq_uring::transport::Local::new(quic::web::Session::raw(conn)),
					)
					.await
					.expect("accept");
				let _ = session_handle.run(driver).await;
				session.closed().await;
			});
		}
	});

	let dial = dial_config(ALPN);

	let subs = [sub_a.clone(), sub_b.clone()];
	worker
		.block_on(async move {
			for sub in subs {
				let client_sock = socket(&handle);
				let conn = quic::client::connect(client_sock, &dial, server_addr, "localhost")
					.await
					.expect("quic connect");
				let (session, driver) = moq_net::Client::new()
					.with_subscriber(sub.clone())
					.connect(
						moq_net::clock::Instant::now(),
						moq_uring::transport::Local::new(quic::web::Session::raw(conn)),
					)
					.await
					.expect("connect");
				let task_handle = handle.clone();
				handle.spawn(async move {
					let _ = task_handle.run(driver).await;
				});

				let bc = {
					let consumer = sub.consume();
					consumer
						.follow("test", None)
						.unwrap()
						.available()
						.await
						.expect("broadcast resolves")
						.unwrap()
				};
				let mut track = bc
					.track("data")
					.expect("track")
					.subscribe(None)
					.await
					.expect("subscribe");
				let mut group = track
					.recv_group()
					.await
					.expect("recv group")
					.expect("track closed prematurely");
				let frame = group.read_frame().await.expect("read frame").expect("frame");
				assert_eq!(&frame.payload[..], PAYLOAD);

				session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
			}
		})
		.expect("worker");

	drop(worker);
	drop(broadcast);
	drop(track);
	drop(sub_a);
	drop(sub_b);
	origins.join().expect("origin drivers");
}
