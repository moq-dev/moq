//! Test and benchmark support hooks for origins.

use super::*;

/// Test-only construction shorthand: build the producer and spawn its driver on
/// the test executor, mirroring what `moq_tokio::origin::spawn` does for
/// applications.
#[cfg(test)]
pub(crate) trait ProduceTest {
	fn produce(self) -> Producer;
}

#[cfg(test)]
impl ProduceTest for Config {
	fn produce(self) -> Producer {
		#[cfg(not(feature = "async"))]
		let self_ = Self {
			update_hold: Duration::ZERO,
			..self
		};
		#[cfg(feature = "async")]
		let self_ = self;
		let (producer, driver) = Producer::new(self_);
		#[cfg(feature = "async")]
		if kio::clock::sim::is_running() {
			kio::clock::sim::spawn(crate::clock::run(driver));
			return producer;
		}
		{
			// A sync test: nothing polls the driver, and dropping it would tear
			// the origin down, so leak it and rely on the synchronous half.
			std::mem::forget(driver);
		}
		producer
	}
}

#[cfg(test)]
impl ProduceTest for Hop {
	fn produce(self) -> Producer {
		Config::from(self).produce()
	}
}

/// Test-only: an origin's config for a local hop.
#[cfg(test)]
impl From<Hop> for Config {
	fn from(hop: Hop) -> Self {
		Self::new(NonZeroU64::new(hop.id).expect("a local hop is non-zero"))
	}
}

/// Test-only: one peer's route selected for `room/a`, which a test withdraws or
/// replaces to drive the [`broadcast::RequestValidity`](crate::model::broadcast::RequestValidity)
/// it hands out.
#[cfg(all(test, feature = "async"))]
pub(crate) struct TestSelection {
	origin: Producer,
	route: Option<Claim>,
	replacement: Option<Claim>,
}

#[cfg(all(test, feature = "async"))]
impl TestSelection {
	const PEER: u64 = 2;

	pub(crate) fn new() -> Self {
		let origin = Hop::new(1).unwrap().produce();
		let route = origin
			.forward("room", RouteInfo::new().with_via(Hop::new(Self::PEER).unwrap()))
			.unwrap();
		Self {
			origin,
			route: Some(route),
			replacement: None,
		}
	}

	/// What a request for `room/a` through the selected route must still hold.
	pub(crate) fn validity(&self) -> crate::model::broadcast::RequestValidity {
		crate::model::broadcast::RequestValidity::for_source(self.route.as_ref().unwrap(), &Path::from_static("room/a"))
	}

	/// The peer withdraws the route.
	pub(crate) fn withdraw(&mut self) {
		self.route = None;
	}

	/// Another identity of the peer takes the path.
	pub(crate) fn replace(&mut self) {
		let route = RouteInfo::new().with_via(Hop::new(Self::PEER).unwrap());
		self.replacement = Some(self.origin.forward("room/a", route).unwrap());
	}
}

/// A judge's view of one path stacked with other identities' routes, for the `rivals` bench.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct RivalBench {
	origin: Producer,
	_driver: Driver,
	_routes: Vec<Route>,
	path: Path,
	serving: Identity,
	/// The rival in turn: its identity and route.
	rival: (Identity, u64),
	horizons: Vec<Horizon>,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl RivalBench {
	/// The judged identity winning `live`, with `identities` other identities announced there
	/// behind it, the best of them the rival in turn.
	pub(crate) fn new(identities: usize) -> Self {
		let (origin, driver) = Producer::new(Config::default());
		let path = Path::new("live").expect("a valid path");
		let announce = |cost: u64| {
			let options = RouteOptions::hidden()
				.with_cost(cost)
				.with_identity(Identity::random(), 0);
			let route = origin.route(path.clone(), options).expect("in scope");
			route.announce().expect("announced");
			route
		};
		let routes: Vec<Route> = (0..=identities as u64).map(announce).collect();
		let serving = routes[0].identity();
		let horizons = vec![Horizon::default()];
		let identity = routes[1].identity();
		let route = {
			let table = origin.shared.read();
			(table.routes)
				.rival(&path, &horizons, &serving, &identity)
				.expect("a rival")
				.route
		};
		Self {
			origin,
			_driver: driver,
			_routes: routes,
			path,
			serving,
			rival: (identity, route),
			horizons,
		}
	}

	/// One more identity announcing at the path and leaving it, the judge looking again after each,
	/// as on every change at the path: what a stacked claim costs a judge that holds its rival.
	pub(crate) fn churn(&mut self) {
		let options = RouteOptions::hidden()
			.with_cost(u64::from(u32::MAX))
			.with_identity(Identity::random(), 0);
		let route = self.origin.route(self.path.clone(), options).expect("in scope");
		route.announce().expect("announced");
		self.look();
		drop(route);
		self.look();
	}

	/// A pass beginning: one walk of the path's ranking for every identity that takes a turn in it.
	pub(crate) fn pass(&self) -> usize {
		let table = self.origin.shared.read();
		(table.routes)
			.rival_identities(&self.path, &self.horizons, &self.serving)
			.len()
	}

	/// What [`JudgeTask::select`] does on a change: the winner, then the rival in turn kept.
	fn look(&self) {
		let table = self.origin.shared.read();
		let winner = (table.routes).best_route(&self.path, Horizon::default(), &HashSet::new(), |_| true);
		assert!(winner.is_some_and(|winner| winner.identity == self.serving));
		let (identity, route) = &self.rival;
		let rival = (table.routes).rival_at(&self.path, &self.horizons, &self.serving, *route);
		assert!(
			rival.is_some_and(|rival| rival.identity == *identity),
			"the rival in turn stays"
		);
	}
}

/// An origin holding a verdict at each of many paths, for the `rivals` bench's `verdicts`.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct VerdictBench {
	origin: Producer,
	_driver: Driver,
	_routes: Vec<Route>,
	/// A path no verdict holds at.
	path: Path,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl VerdictBench {
	/// `verdicts` paths, each with a silent identity demoted for a live one.
	pub(crate) fn new(verdicts: usize) -> Self {
		let (origin, driver) = Producer::new(Config::default());
		let mut routes = Vec::with_capacity(2 * verdicts);
		for index in 0..verdicts {
			let path = Path::new(&format!("live/{index}")).expect("a valid path");
			let announce = |cost: u64| {
				let options = RouteOptions::hidden()
					.with_cost(cost)
					.with_identity(Identity::random(), 0);
				let route = origin.route(path.clone(), options).expect("in scope");
				route.announce().expect("announced");
				route
			};
			let (silent, live) = (announce(0), announce(1));
			origin.shared.lock().demote(&path, silent.identity(), live.identity());
			routes.extend([silent, live]);
		}
		assert_eq!(origin.shared.read().routes.demoted.len(), verdicts);
		Self {
			origin,
			_driver: driver,
			_routes: routes,
			path: Path::new("other").expect("a valid path"),
		}
	}

	/// A route announcing at a path no verdict holds at, and leaving it.
	pub(crate) fn churn(&mut self) {
		let options = RouteOptions::hidden().with_identity(Identity::random(), 0);
		let route = self.origin.route(self.path.clone(), options).expect("in scope");
		route.announce().expect("announced");
		drop(route);
	}
}
