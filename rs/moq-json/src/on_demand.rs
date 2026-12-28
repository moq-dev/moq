//! A broadcast that serves a track on demand, for the tests of how a producer's drop ends it.

use futures_util::FutureExt;

/// A broadcast serving `name` on demand: a lookup of the track asks its handler for a producer.
pub(crate) struct OnDemand {
	_broadcast: moq_net::broadcast::Producer,
	requests: moq_net::broadcast::Requests,
	consumer: moq_net::broadcast::Consumer,
	name: &'static str,
}

impl OnDemand {
	pub(crate) fn new(name: &'static str) -> Self {
		let broadcast = moq_net::broadcast::Info::new().produce();
		Self {
			requests: broadcast.requests(),
			consumer: broadcast.consume(),
			_broadcast: broadcast,
			name,
		}
	}

	/// The track by name, which a consumer looks up as it subscribes.
	pub(crate) fn track(&self) -> moq_net::track::Consumer {
		self.consumer.track(self.name).unwrap()
	}

	/// Look the track up, as a reader joining it does.
	pub(crate) fn join(&self) -> kio::Pending<moq_net::track::Subscribing> {
		self.track().subscribe(None)
	}

	/// Look the track up and accept the request that queues, returning its producer and reader.
	pub(crate) fn serve(&mut self) -> (moq_net::track::Producer, moq_net::track::Subscriber) {
		let reader = self.join();
		let request = self.requests.requested_track().now_or_never().unwrap().unwrap();
		let track = request.accept(moq_net::track::Info::default());
		(track, reader.now_or_never().unwrap().unwrap())
	}

	/// Whether the broadcast asked its handler for the track again.
	pub(crate) fn asked_again(&mut self) -> bool {
		self.requests.requested_track().now_or_never().is_some()
	}
}
