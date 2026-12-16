//! The front owns a verdict and a route reader, never a group writer or a fill queue.
use super::super::resume;
use super::*;

impl TrackState {
	fn spawn_routed(
		broadcast: Arc<broadcast::Info>,
		meta: bool,
		routes: resume::Consumer,
	) -> kio::Producer<RoutedState> {
		let cache = cache::Track::routed(broadcast.pool.clone());
		routes.bind_skips(&cache);
		let subscriptions = SubscriptionsLock::default();
		subscriptions.lock().account = Some(cache.clone());
		kio::Producer::new(SendCell::new(State {
			#[cfg(debug_assertions)]
			reuse: Default::default(),
			broadcast,
			meta,
			cache,
			subscriptions,
			data: routes,
			publication: Publication::Pending,
			info: None,
			outcome: Outcome::Open,
		}))
	}
}

impl RoutedState {
	pub(super) fn reject(&mut self, err: Error, retry: Option<Duration>) {
		self.outcome = Outcome::Aborted {
			err,
			end: None,
			resume: None,
			retry,
		};
	}

	pub(super) fn poll_complete(front: &kio::ConsumerPassive<Self>, waiter: &kio::Waiter) -> Poll<Result<()>> {
		match ready!(front.poll(waiter, |state| state.poll_outcome())) {
			Ok(outcome) => Poll::Ready(outcome),
			Err(_) => Poll::Ready(Err(Error::Dropped)),
		}
	}

	fn poll_outcome(&self) -> Poll<Result<()>> {
		if self.outcome.end().is_some() {
			Poll::Ready(Ok(()))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}
}

/// A pending front request. The routes already answer reads while its info is in flight.
pub(in super::super) struct RouteRequest {
	key: Key,
	pub(super) state: kio::Producer<RoutedState>,
}

impl RouteRequest {
	pub(in super::super) fn new(
		broadcast: Arc<broadcast::Info>,
		key: impl Into<Key>,
		routes: resume::Consumer,
	) -> Self {
		let key = key.into();
		Self {
			state: TrackState::spawn_routed(broadcast, key.meta, routes),
			key,
		}
	}

	pub(in super::super) fn key(&self) -> &Key {
		&self.key
	}

	pub(in super::super) fn weak(&self) -> TrackWeak {
		TrackWeak {
			key: self.key.clone(),
			state: Backend::Routed(self.state.passive()),
		}
	}

	/// The track being requested, without joining its demand.
	pub(in super::super) fn peek(&self) -> Passive {
		Backend::Routed(self.state.passive().consume_passive())
	}

	pub(in super::super) fn claim(self) -> Self {
		if let Ok(mut state) = self.state.write() {
			state.claim();
		}
		self
	}

	pub(in super::super) fn watch_subscription(&self, waiter: &kio::Waiter) {
		watch_combined(&self.state, waiter);
	}

	pub(in super::super) fn accept(self, info: Info) -> RouteProducer {
		if let Ok(mut state) = self.state.write() {
			state.publish(info.clone());
		}
		RouteProducer { request: self, info }
	}

	pub(in super::super) fn reject(self, err: Error) {
		self.refuse(err, None);
	}

	pub(in super::super) fn refuse(self, err: Error, retry: Option<Duration>) {
		if let Ok(mut state) = self.state.write() {
			state.reject(err, retry);
			state.close();
		}
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn consume(&self) -> Consumer {
		Consumer::new(self.key.name.clone(), self.peek())
	}
}

/// Only the metadata and lifetime of an accepted front track. Its copies supply its content.
pub(crate) struct RouteProducer {
	request: RouteRequest,
	info: Info,
}

impl RouteProducer {
	pub(in super::super) fn info(&self) -> &Info {
		&self.info
	}

	pub(in super::super) fn watch_subscription(&self, waiter: &kio::Waiter) {
		self.request.watch_subscription(waiter);
	}

	pub(in super::super) fn finish(self) {
		if let Ok(mut state) = self.request.state.write() {
			// The logical channel itself produced no groups. Readers drain the serving
			// copy to its own end through resume, even after this channel closes.
			state.outcome = Outcome::Sealed(End {
				at: Position::group(0),
				tail: TailState::Local,
				settled: AtomicBool::new(true),
			});
			state.close();
		}
	}

	pub(in super::super) fn abort(self, err: Error) {
		self.request.reject(err);
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn consume(&self) -> Consumer {
		self.request.consume()
	}

	#[cfg(test)]
	pub(in super::super) fn weak(&self) -> TrackWeak {
		self.request.weak()
	}
}
