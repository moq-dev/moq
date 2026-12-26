//! Shared scaffolding for exporter tests.

pub(crate) use crate::test_support::media::*;

/// The root clocks a broadcast's catalog snapshots carry, read off its `catalog.json` track.
pub(crate) struct Clocks(crate::catalog::hang::Consumer);

impl Clocks {
	/// Subscribe before importing, so the first snapshot is not missed.
	pub(crate) async fn subscribe(consumer: &moq_net::broadcast::Consumer) -> Self {
		let track = consumer.track(hang::Catalog::DEFAULT_NAME).unwrap();
		Self(crate::catalog::hang::Consumer::new(track))
	}

	/// The clock of every snapshot published since the last call, without waiting.
	pub(crate) fn drain(&mut self) -> Vec<Option<hang::catalog::Clock>> {
		let waiter = kio::Waiter::noop();
		let mut clocks = Vec::new();
		while let std::task::Poll::Ready(catalog) = self.0.poll_next(&waiter) {
			let Some(catalog) = catalog.unwrap() else { break };
			clocks.push(catalog.value.sync.clock);
		}
		clocks
	}
}

impl Lazy {
	/// Where a container writes this group's frames.
	pub(crate) fn writer(&mut self) -> crate::container::Writer<'_> {
		crate::container::Writer::creating(&self.track, &mut self.group, self.requests.as_ref())
	}

	/// Write a frame, creating the group with it when it is the first.
	pub(crate) fn write_frame<B: moq_net::IntoBytes>(
		&mut self,
		timestamp: moq_net::Timestamp,
		data: B,
	) -> moq_net::Result<()> {
		self.writer().write_frame(timestamp, data)
	}
}
