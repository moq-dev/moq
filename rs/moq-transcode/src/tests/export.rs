use super::*;
use moq_mux::container::ts::Export;
use std::{task::Poll, time::Duration};

type Snapshot = moq_json::Timed<moq_mux::catalog::hang::Catalog>;

// Deliver the transcoder's snapshots independently of its media, as on separate streams.
struct Catalog(tokio::sync::mpsc::Receiver<Snapshot>);

impl moq_mux::catalog::Stream for Catalog {
	type Ext = ();

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<moq_mux::Result<Option<Snapshot>>> {
		self.0.poll_recv(&mut waiter.context()).map(Ok)
	}
}

/// An export follows a rung's replacement whether its catalog or the retirement arrives first, and
/// fails when the rung ends while still listed.
#[tokio::test(start_paused = true)]
async fn an_export_follows_a_replaced_rung() {
	for order in [Order::RungFirst, Order::CatalogFirst, Order::StillListed] {
		replace(order).await;
	}
}

enum Order {
	RungFirst,
	CatalogFirst,
	StillListed,
}

async fn replace(order: Order) {
	let mut source = source_catalog(320, 240);
	let mut run = Running::start(&source.broadcast, software(&[120]));
	let mut first = await_timed(&mut run.catalogs, |c| c.video.renditions.contains_key("video/120p")).await;
	first.value.video.renditions.retain(|name, _| name == "video/120p");
	let (send, recv) = tokio::sync::mpsc::channel(1);
	send.try_send(first.clone()).unwrap();
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let input = moq_mux::Source::pinned(origin.consume(), run.output.clone());
	let mut export = Export::new(input, Catalog(recv), Duration::ZERO);
	let group = media_group(&source._track, Open::Append, frames(0, 12));
	assert!(export.next().await.unwrap().unwrap().keyframe);
	let mut retired = subscribe(&run.output, "video/120p").await;
	let mut avc = moq_mux::codec::h264::Avc1::new();
	let mut replacement = frames(12, 12);
	for frame in &mut replacement {
		frame.payload = avc.transform(frame.payload.clone()).unwrap().unwrap();
	}
	let mut described = source.video();
	described.description = Some(avc.avcc().unwrap().clone());
	source.publish("video", described);
	let mut next = await_timed(&mut run.catalogs, |c| c.video.renditions.contains_key("video/120p.2")).await;
	assert!(!next.value.video.renditions.contains_key("video/120p"));
	next.value.video.renditions.retain(|name, _| name == "video/120p.2");

	// Retirement waits for the open group. Drain all available output before
	// allowing the other event through.
	if matches!(order, Order::CatalogFirst) {
		send.try_send(next).unwrap();
		drain(&mut export);
		group.finish().unwrap();
		assert!(retired.finished().await.is_err());
	} else {
		group.finish().unwrap();
		assert!(retired.finished().await.is_err());
		drain(&mut export);
		// The source edit can arrive separately from the ladder rebuilt for it.
		send.try_send(first).unwrap();
		drain(&mut export);
		if matches!(order, Order::StillListed) {
			drop(send);
			assert!(export.next().await.is_err());
			return;
		}
		send.try_send(next).unwrap();
	}
	media_group(&source._track, Open::Append, replacement).finish().unwrap();
	loop {
		let frame = export.next().await.unwrap().expect("export ended at retirement");
		if frame.keyframe {
			break;
		}
	}
}

fn drain(export: &mut Export<Catalog>) {
	while let Poll::Ready(frame) = export.poll_next(&kio::Waiter::noop()) {
		frame.unwrap().expect("export ended at retirement");
	}
}
