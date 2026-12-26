use super::*;

pub(in super::super) struct SubscriberDriver {
	subscriber: Subscriber,
	/// Aborts whatever is still subscribed when the session ends.
	cleanup: SubscriptionCleanup,
	/// Which prefixes to ask the peer about.
	discovery: crate::discovery::Discovery,
	/// The discovery implementation is exclusive by protocol version. Keeping the
	/// two implementations in one enum avoids retaining the legacy task set on lite-07.
	discovery_tasks: DiscoveryTasks,
	/// Drop the sources after active subscription cleanup but before the group receivers:
	/// each lingering copy must end its open groups before their receivers cancel them.
	pub(super) sources: kio::Tasks<SourceServe>,
	/// The groups copied between subscriptions continuing one another.
	pumps: kio::Tasks<Pump>,
	pub(super) uni: UniAccept,
	/// PROBE feedback; finishes quietly when unsupported or given up on.
	bandwidth: Option<RecvBandwidth>,
	/// Datagram receive; inert on a version or transport without datagrams.
	datagrams: Option<DatagramRecv>,
}

pub(super) enum DiscoveryTasks {
	/// One machine per prefix, each woken independently. A clean publisher FIN retires
	/// its prefix, while only an error ends the session. Dropping a machine resets its
	/// stream and retracts its routes.
	Announces {
		tasks: kio::Tasks<AnnouncePrefix>,
		prefixes: HashMap<Path, kio::TaskKey>,
		/// The auth epoch last applied, so a new limit holds back or brings back routes.
		auth_epoch: u64,
	},
	/// Lite-07's one Announce Stream, or the link's claims, kept separate from idle
	/// group/frame polls so they skip its channel polls and flushes.
	Routes {
		tasks: kio::Tasks<RoutesTask>,
		key: kio::TaskKey,
	},
}

/// Where a session that exchanges routes gets the peer's from.
pub(in super::super) enum Routes {
	/// Its own Announce Streams, which also answer the peer.
	Streams(route_stream::Publish),
	/// The link beneath it.
	Link(Arc<super::super::link::Rights>, Box<dyn super::super::link::Keep>),
}

pub(super) enum RoutesTask {
	Streams(route_stream::RouteStream),
	Link(linked::Linked),
}

impl RoutesTask {
	pub(super) fn new(subscriber: Subscriber, routes: Routes) -> Self {
		match routes {
			Routes::Streams(publish) => Self::Streams(route_stream::RouteStream::new(subscriber, publish)),
			Routes::Link(link, keeper) => Self::Link(linked::Linked::new(subscriber, link, keeper)),
		}
	}

	pub(super) fn update(&mut self, changes: impl Iterator<Item = crate::discovery::Change>) {
		match self {
			Self::Streams(routes) => routes.update(changes),
			Self::Link(routes) => routes.update(changes),
		}
	}
}

impl kio::Task for RoutesTask {
	type Output = Error;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		match self {
			Self::Streams(routes) => routes.poll(waiter),
			Self::Link(routes) => {
				routes.poll(waiter);
				// The link's close ends the session through its transport.
				Poll::Pending
			}
		}
	}
}

impl SubscriberDriver {
	pub fn new(
		subscriber: Subscriber,
		early: Vec<Reader<crate::transport::boxed::RecvStream, Version>>,
		trailing: Option<Reader<crate::transport::boxed::RecvStream, Version>>,
		client: bool,
		routes: Routes,
	) -> Self {
		// Lite03/04 mark no initial set, so a watch would read as synced before the peer
		// answers it. Asking for everything at connect keeps their discovery eager instead.
		let lazy = client && !matches!(subscriber.version, Version::Lite03 | Version::Lite04);
		Self {
			discovery: crate::discovery::Discovery::new(&subscriber.origin, lazy, subscriber.runtime.clone()),
			discovery_tasks: if subscriber.version.has_routes() {
				let mut tasks = kio::Tasks::new();
				let key = tasks.insert(RoutesTask::new(subscriber.clone(), routes));
				DiscoveryTasks::Routes { tasks, key }
			} else {
				DiscoveryTasks::Announces {
					tasks: kio::Tasks::new(),
					prefixes: HashMap::new(),
					auth_epoch: 0,
				}
			},
			cleanup: SubscriptionCleanup(subscriber.subscribes.clone(), subscriber.datagrams.clone()),
			uni: UniAccept::new(subscriber.clone(), early, trailing),
			bandwidth: Some(RecvBandwidth::new(subscriber.clone())),
			datagrams: Some(DatagramRecv::new(subscriber.clone())),
			sources: kio::Tasks::new(),
			pumps: kio::Tasks::new(),
			subscriber,
		}
	}

	/// Close the direct broadcast request queue and drop any unserved requests so their
	/// sources close immediately.
	pub fn close_direct(&self) {
		self.subscriber.direct.close();
		while let Ok(Some(_)) = self.subscriber.direct.try_pop() {}
	}

	/// End every active subscription with the error that ended the session.
	pub fn abort(&self, err: &Error) {
		// Before the subscribe map, so a TRACK_INFO request dropped with this driver
		// rejects with `err` rather than `Dropped`.
		self.subscriber.note_end(err);
		// Before the copies they serve, so each front reads what its copy fails with as its
		// source going, not as the track's verdict.
		for source in self.sources.iter() {
			source.source.close();
		}
		self.cleanup.abort(err);
	}

	/// Read what the closed transport already delivered: the buffered uni streams, then
	/// the subscribe responses. Serve machines wait for the group streams, since ending a
	/// subscription removes the state their tails are delivered into.
	pub fn poll_drain(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let closed = self.uni.poll(waiter).is_ready();
		let _ = self.uni.children.poll(waiter);
		self.poll_pumps(waiter);
		// Streams parked on a TRACK_INFO wait for their source to read it, which accepts them
		// or ends their subscription. Either wakes this.
		let parked = self.subscriber.park_waits.load(atomic::Ordering::Relaxed);
		if closed && parked > 0 && self.uni.children.len() == parked {
			let _ = self.sources.poll(waiter);
			self.subscriber.end_datagrams();
			return Poll::Pending;
		}
		// Once every remaining stream waits on a SETUP that never arrived, none of
		// them can deliver it: the peer can open no more.
		let stuck = self.subscriber.peer_setup.ietf().is_none()
			&& self.uni.children.len() == self.subscriber.setup_waits.load(atomic::Ordering::Relaxed);
		if !closed || !(self.uni.children.is_empty() || stuck) {
			return Poll::Pending;
		}
		// The peer's close can win the race against a SUBSCRIBE FIN it sent first, and on
		// Lite03/04 that FIN is the only end: read it, so the track finishes rather than
		// aborts. Each source reads its streams once, then retires on the closed session.
		let _ = self.sources.poll(waiter);
		self.subscriber.end_datagrams();
		Poll::Ready(())
	}

	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			let mut changes = std::iter::from_fn(|| match self.discovery.poll(waiter) {
				Poll::Ready(change) => Some(change),
				Poll::Pending => None,
			});
			match &mut self.discovery_tasks {
				DiscoveryTasks::Routes { tasks, key } => {
					// An edit occupies the stream until its answer. Fold ready changes into it
					// so siblings need no extra round trip.
					if let Some(first) = changes.next()
						&& let Some(mut routes) = tasks.remove(*key)
					{
						routes.update(std::iter::once(first).chain(changes));
						*key = tasks.insert(routes);
					}
					let mut failed = None;
					let _ = tasks.poll_each(waiter, |_, err| {
						failed.get_or_insert(err);
					});
					if let Some(err) = failed {
						return Poll::Ready(Err(err));
					}
				}
				DiscoveryTasks::Announces {
					tasks,
					prefixes,
					auth_epoch,
				} => {
					for change in changes {
						match change {
							crate::discovery::Change::Open(prefix, snapshot) => {
								let machine = AnnouncePrefix::new(self.subscriber.clone(), prefix.clone(), snapshot);
								prefixes.insert(prefix, tasks.insert(machine));
							}
							crate::discovery::Change::Close(prefix) => {
								if let Some(key) = prefixes.remove(&prefix) {
									tasks.remove(key);
								}
							}
						}
					}
					let mut permit = None;
					while let Poll::Ready(next) =
						(self.subscriber.auth).poll_permit(crate::auth::Direction::Subscribe, auth_epoch, waiter)
					{
						permit = Some(next);
					}
					if let Some(permit) = permit {
						let mut machines: Vec<_> =
							(prefixes.drain()).filter_map(|(_, key)| tasks.remove(key)).collect();
						let limited = limit(&permit, &mut machines);
						for machine in machines {
							prefixes.insert(machine.prefix.clone(), tasks.insert(machine));
						}
						if let Err(err) = limited {
							// As a failed stream does: a set the peer never delivered never lands.
							self.subscriber.origin.unsync();
							return Poll::Ready(Err(err));
						}
					}
				}
			}
			let mut ended = Vec::new();
			let mut failed = None;
			if let DiscoveryTasks::Announces { tasks, .. } = &mut self.discovery_tasks {
				let _ = tasks.poll_each(waiter, |machine, res| match res {
					Ok(()) => ended.push(machine.prefix),
					Err(err) => {
						failed.get_or_insert(err);
					}
				});
			}
			if let Some(err) = failed {
				return Poll::Ready(Err(err));
			}
			if ended.is_empty() {
				break;
			}
			if let DiscoveryTasks::Announces { prefixes, .. } = &mut self.discovery_tasks {
				for prefix in ended {
					prefixes.remove(&prefix);
					self.discovery.ended(&prefix);
				}
			}
		}
		if let Poll::Ready(res) = self.uni.poll(waiter) {
			return Poll::Ready(res);
		}
		if let Some(bandwidth) = &mut self.bandwidth {
			match bandwidth.poll(waiter) {
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Ready(Ok(())) => self.bandwidth = None,
				Poll::Pending => {}
			}
		}

		// Datagrams go around the sources, which decode the answers that register their
		// routes and the ends that remove them. A publisher sends a track's first datagram
		// right behind its answer and its last right before its end, often in the same
		// packet. So the datagrams of known tracks go first, those with no known track wait
		// for the sources' answers, and the ends the sources read apply after both, once the
		// datagrams queued with them are read.
		if let Poll::Ready(Err(err)) = self.poll_datagrams(waiter, true) {
			return Poll::Ready(Err(err));
		}

		// Sources minted by the announce half and direct single-session requests; their
		// completion never ends the session.
		while let Poll::Ready(Ok(minted)) = self.subscriber.sources.poll_pop(waiter) {
			self.sources.push(SourceServe::new(self.subscriber.clone(), minted));
		}
		while let Poll::Ready(Ok(req)) = self.subscriber.direct.poll_pop(waiter) {
			self.sources.push(SourceServe::new(
				self.subscriber.clone(),
				MintedSource {
					path: req.path,
					identity: None,
					node: None,
					source: req.source,
					handlers: req.handlers,
					route: None,
				},
			));
		}
		let _ = self.sources.poll(waiter);

		self.poll_pumps(waiter);

		let routed = self.poll_datagrams(waiter, false);
		// A pass the budget cut short leaves datagrams queued, which may have come with an end:
		// its ends wait for a later poll's pass to read the queue empty.
		if self.datagrams.as_ref().is_none_or(|recv| recv.caught_up) {
			self.subscriber.end_datagrams();
		}
		if let Poll::Ready(Err(err)) = routed {
			return Poll::Ready(Err(err));
		}

		Poll::Pending
	}

	/// Copy groups between the subscriptions continuing one another, once their streams are read.
	fn poll_pumps(&mut self, waiter: &kio::Waiter) {
		while let Poll::Ready(Ok(pump)) = self.subscriber.pumps.poll_pop(waiter) {
			self.pumps.push(pump);
		}
		let _ = self.pumps.poll(waiter);
	}

	/// Route the ready datagrams, see [`DatagramRecv::poll`]; ready only with the error that
	/// ends the session.
	fn poll_datagrams(&mut self, waiter: &kio::Waiter, hold: bool) -> Poll<Result<(), Error>> {
		if let Some(datagrams) = &mut self.datagrams {
			match datagrams.poll(waiter, hold) {
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Ready(Ok(())) => self.datagrams = None,
				Poll::Pending => {}
			}
		}
		Poll::Pending
	}
}

impl Drop for SubscriberDriver {
	fn drop(&mut self) {
		self.close_direct();
		// `abort` already recorded a session error when the driver failed. A driver
		// dropped without that still has to name an end before its setup machines drop.
		self.subscriber.note_end(&Error::Session(crate::SessionError::Cancel));
		// The route stream disconnects before `cleanup` aborts what is still subscribed, so
		// the routes through this session have left the route layer by the time a reader
		// sees its copy fail, and a front fails over rather than ending.
		if let DiscoveryTasks::Routes { tasks, key } = &mut self.discovery_tasks {
			let _ = tasks.remove(*key);
		}
	}
}

/// Accepts incoming uni streams (GROUP data plus the peer's SETUP) and drives
/// each as a child machine. Resolves only on a transport error.
pub(super) struct UniAccept {
	subscriber: Subscriber,
	children: kio::Tasks<UniServe>,
}

impl UniAccept {
	pub(super) fn new(
		subscriber: Subscriber,
		early: Vec<Reader<crate::transport::boxed::RecvStream, Version>>,
		trailing: Option<Reader<crate::transport::boxed::RecvStream, Version>>,
	) -> Self {
		let mut children = kio::Tasks::new();
		if let Some(reader) = trailing {
			children.push(UniServe {
				subscriber: subscriber.clone(),
				state: UniState::SetupTrailing { reader },
			});
		}
		for reader in early {
			children.push(UniServe {
				subscriber: subscriber.clone(),
				state: UniState::Start {
					reader: reader.with_stats(subscriber.origin.stats()),
				},
			});
		}
		Self { subscriber, children }
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let _ = self.children.poll(waiter);

		// MAX_STREAMS credit alone lets one poll accept thousands of streams, so a peer
		// opening them at once must not hold the session's other tasks. A yield has woken
		// the task, and this always ends Pending, so the children below still run.
		let mut budget = kio::coop::Budget::new(32);
		while budget.poll_yield(waiter).is_ready() {
			match self.subscriber.session.poll_accept_uni(waiter) {
				Poll::Ready(Ok(stream)) => {
					self.children.push(UniServe {
						subscriber: self.subscriber.clone(),
						state: UniState::Start {
							reader: Reader::new(stream, self.subscriber.version)
								.with_stats(self.subscriber.origin.stats()),
						},
					});
					// Start each child before accepting the next. The set polls by slot, from a
					// rotating start, and reuses freed slots, so a burst started together would
					// read its headers in no particular order: a group stream whose bytes are
					// here opens its group in the order the streams arrived.
					let _ = self.children.poll(waiter);
				}
				Poll::Ready(Err(err)) => return Poll::Ready(Err(Error::from_transport(err))),
				Poll::Pending => break,
			}
		}
		Poll::Pending
	}
}
