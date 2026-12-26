//! A held answer belongs to its prefix route; a published job has its own route.

use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::{Timestamp, Version, broadcast, origin, track};

use crate::support::harness::{MockConnectOptions, connect_mock, spawn};

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

async fn first_subscribe(version: &str, publish: bool) {
	let version: Version = version.parse().unwrap();
	let server = origin(1);
	let client = origin(2);
	let requests = server.claim("", origin::RouteOptions::default()).unwrap();
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(server.consume());
	options.client_subscribe = Some(client.clone());
	let _pair = connect_mock(options).await;

	let remote = client.consume().request("camera", None).await.unwrap();
	let read = async {
		let mut reader = remote.track("video")?.subscribe(None).await?;
		let mut group = reader
			.recv_group()
			.await?
			.ok_or(moq_net::Error::Stream(moq_net::StreamError::Unroutable))?;
		let frame = group
			.read_frame()
			.await?
			.ok_or(moq_net::Error::Stream(moq_net::StreamError::Unroutable))?;
		Ok::<_, moq_net::Error>(frame.payload)
	};
	// A held broadcast needs no origin or announcement of its own.
	let held = broadcast::Info::new().produce();
	let held_track = held
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let group = held_track
		.append_group(Frame::new(Timestamp::ZERO, b"held".as_slice()))
		.unwrap();
	group.finish().unwrap();
	let handler = async {
		if publish {
			let prepared = requests
				.requested()
				.await
				.unwrap()
				.route(origin::RouteOptions::hidden())
				.unwrap();
			let track = prepared
				.broadcast()
				.create_track(
					"video",
					track::Info::default().with_timescale(moq_net::Timescale::MILLI),
				)
				.unwrap();
			let group = track
				.append_group(Frame::new(Timestamp::ZERO, b"held".as_slice()))
				.unwrap();
			group.finish().unwrap();
			prepared.announce().unwrap();
			Some((prepared, track))
		} else {
			requests.requested().await.unwrap().serve(&held);
			None
		}
	};
	let (result, _route) = futures_util::future::join(read, handler).await;
	if publish {
		assert!(
			result.is_err(),
			"{version}: an exact route of its own identity did not reset the first subscribe"
		);
	} else {
		assert_eq!(result.unwrap().as_ref(), b"held", "{version}");
	}
}

macro_rules! cases {
	($($name:ident: $version:literal, $publish:literal;)*) => {$(
		#[kio::test]
		async fn $name() {
			kio::clock::timeout(Duration::from_secs(10), first_subscribe($version, $publish))
				.await.expect("first subscribe stalled");
		}
	)*};
}

cases! {
	serve_ietf18: "moq-transport-18", false;
	serve_ietf22: "moq-transport-22", false;
	serve_lite06: "moq-lite-06", false;
	serve_lite07: "moq-lite-07", false;
	publish_ietf18: "moq-transport-18", true;
	publish_ietf22: "moq-transport-22", true;
	publish_lite06: "moq-lite-06", true;
	publish_lite07: "moq-lite-07", true;
}
