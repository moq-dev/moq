//! TEMPORARY MIGRATION: reads video from a moq-cli 0.22.0-0.22.4 publisher, whose groups each end
//! with an empty frame at the next group's start. Delete in 0.23 with `track::Rule` in moq-net.
//!
//! Reads GROUPS groups of the broadcast's first video rendition over moq-lite-07 to their clean
//! end, and requires each one's last frame to share the next one's start. A dropped group breaks
//! that chain, and so does a publisher that writes no such frame. Keep in step with
//! `test/interop/clients/js-native/boundary.ts`.
//!
//!     interop-boundary URL BROADCAST [FINGERPRINT]
use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, ensure};
use moq_mux::catalog::{CatalogFormat, Stream};
use moq_net::track::{Range, Start, Subscription};

const GROUPS: usize = 8;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let args: Vec<_> = std::env::args().collect();
	ensure!(
		args.len() == 3 || args.len() == 4,
		"usage: interop-boundary URL BROADCAST [FINGERPRINT]"
	);
	let url: url::Url = args[1].parse()?;
	let mut config = moq_tokio::connect::Config::default();
	config.version.push("moq-lite-07".parse().map_err(anyhow::Error::msg)?);
	config.websocket.enabled = Some(false);
	config.tls.fingerprint.extend(args.get(3).cloned());
	let client = config.init(Default::default())?.with_reconnect(false);

	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let session = client.clone().with_subscriber(origin).connect(url).await?;
	let broadcast = consumer
		.follow(&args[2], None)?
		.available()
		.await?
		.context("went offline before serving")?;

	let mut catalogs = moq_mux::catalog::Consumer::<()>::new(&broadcast, CatalogFormat::Hang).await?;
	let name = loop {
		let catalog = catalogs.next().await?.context("catalog ended without video")?.value;
		if let Some((name, _)) = catalog.video.enabled().next() {
			break name.clone();
		}
	};

	// A budget wide enough that no group is given up for being late: a missing one was refused.
	let live = Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(Duration::from_secs(10)),
	});
	let mut track = broadcast
		.track(&name)?
		.subscribe(Subscription::default().with_ranges([live]))
		.await?;
	// Each group's last frame, by the group's start.
	let mut last = BTreeMap::new();
	while last.len() < GROUPS {
		let mut group = track.recv_group().await?.context("track ended early")?;
		let mut at = None;
		while let Some(frame) = group.read_frame().await? {
			at = Some(frame.timestamp.value());
		}
		last.insert(group.start, at.context("empty group")?);
	}
	for ((start, last), next) in last.iter().zip(last.keys().skip(1)) {
		ensure!(
			last == next,
			"group {start} ends with a frame at {last}, and the next group read starts at {next}"
		);
	}

	eprintln!("boundary clean groups={GROUPS}");
	session.close().await?;
	client.close().await;
	Ok(())
}
