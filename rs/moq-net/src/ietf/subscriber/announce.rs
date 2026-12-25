use super::*;

/// A publisher's answer to a SUBSCRIBE, or to the REQUEST_UPDATE resuming one.
pub(super) enum Answer {
	Accepted(Accepted),
	/// A REQUEST_ERROR: the error its code reads as, and the Retry Interval it asked for.
	Refused(Error, Duration),
}

/// What a subscription is for: the origin's request, until the first SUBSCRIBE_OK
/// accepts it, then the copy it became, subscribed again after lingering.
pub(super) enum Target {
	Request(track::Request),
	Resume(Idle),
}

impl Target {
	/// The subscribers' aggregate demand.
	pub(in crate::ietf::subscriber) fn subscription(&self) -> Option<track::Subscription> {
		match self {
			Self::Request(request) => request.subscription(),
			Self::Resume(idle) => idle.track.subscription(),
		}
	}

	/// The group a join asked for past the newest cached, which a new SUBSCRIBE carries as
	/// NEW_GROUP_REQUEST. A request has nothing cached for a join to be judged against.
	pub(in crate::ietf::subscriber) fn new_group(&self) -> Option<u64> {
		let Self::Resume(idle) = self else {
			return None;
		};
		let wanted = idle.demand.asked()?;
		let latest = idle.track.latest_key()?;
		(wanted > latest).then_some(wanted)
	}

	pub(in crate::ietf::subscriber) fn producer(&self) -> Option<&track::Producer> {
		match self {
			Self::Request(_) => None,
			Self::Resume(idle) => Some(&idle.track),
		}
	}

	/// The subscription could not be made: the track fails with `err`.
	pub(in crate::ietf::subscriber) fn fail(self, err: Error) {
		match self {
			Self::Request(request) => request.reject(err),
			Self::Resume(idle) => {
				let _ = idle.track.abort(err);
			}
		}
	}
}

/// The model's info for a track a `version` publisher described (SUBSCRIBE_OK or
/// TRACK_STATUS_OK).
///
/// The copy keeps the units the publisher declared, so it matches a copy of the same
/// identity that arrived over another route: resuming across routes refuses one whose
/// metadata differs. A sealed TIMESCALE travels downstream unchanged, so it must too.
pub(super) fn accepted_info(properties: &ietf::Properties, version: Version) -> track::Info {
	let mut info = track::Info::default()
		.with_compression(match properties.compress {
			true => crate::track::Compression::Deflate,
			false => crate::track::Compression::None,
		})
		.with_timescale(properties.timescale)
		.with_max_age(properties.max_cache_duration)
		// A track without the property gets the default.
		.with_priority(super::priority::from_wire(
			properties.priority.unwrap_or(super::priority::DEFAULT_WIRE),
		))
		// A publisher answering NEW_GROUP_REQUEST refreshes on any join with a delta to skip;
		// this session carries the request back to it.
		.with_refresh(track::Refresh::default().with_ratio(properties.dynamic_groups.then_some(0)));
	info.properties = Some(std::sync::Arc::new(crate::model::object::TrackProperties {
		version,
		values: properties.unknown.clone(),
	}));
	info
}

/// Why a track a `version` publisher answered with `properties` is neither processed nor
/// forwarded, if it is not.
pub(super) fn refused(
	properties: &ietf::Properties,
	version: Version,
	negotiated: bool,
) -> Option<ietf::properties::Refused> {
	if properties.compress && !negotiated {
		return Some(ietf::properties::Refused::Extension);
	}
	let info = accepted_info(properties, version);
	info.properties.as_deref()?.refused(&info)
}

/// The Largest Group a subscription knows: its SUBSCRIBE_OK's, or a newer one since.
pub(super) fn largest_group(track: &track::Producer, answer: Option<ietf::Location>) -> Option<u64> {
	answer.map(|largest| largest.group).max(track.latest_key())
}

/// Whether `subscription` needs a live feed for a copy whose publisher reported its Largest
/// Object in group `edge`: a reader asked for it ([`track::Subscription::feed`]), or one of
/// its ranges is open, counts back from the live edge, or reaches the group the publisher
/// may still be writing. Ranges wholly below it read only history, which fills serve when
/// each names one key. A wider one subscribes instead: its fill would FETCH every key in it,
/// which a previous release answers only for one group.
pub(super) fn wants_feed(subscription: &track::Subscription, edge: Option<u64>) -> bool {
	if subscription.ranges.is_empty() {
		return false;
	}
	let history = subscription.start().is_some() && subscription.end().zip(edge).is_some_and(|(end, edge)| end <= edge);
	// An empty range, ending before it starts, fetches nothing either.
	let one_key = subscription.ranges.iter().all(|range| {
		matches!(
			(range.start, range.end),
			(track::Start::Time(start), Some(end)) if end <= start
		)
	});
	subscription.feed || !history || !one_key
}

/// A copy with no subscription upstream, kept for fetches and a returning subscriber.
pub(super) struct Idle {
	pub(in crate::ietf::subscriber) track: track::Producer,
	/// Serves its cache misses with a group FETCH, subscribed or not.
	pub(in crate::ietf::subscriber) dynamic: track::Requests,
	pub(in crate::ietf::subscriber) demand: track::Demand,
	/// The Track Properties the publisher declared for the copy. A resumed SUBSCRIBE that
	/// opts out of them is answered without them, so the copy keeps these.
	pub(in crate::ietf::subscriber) properties: ietf::Properties,
	/// The publisher ended the track, so a returning subscriber reads the copy as it is.
	pub(in crate::ietf::subscriber) finished: bool,
}

pub(super) struct TrackState {
	pub(in crate::ietf::subscriber) datagram: Option<crate::datagram::Producer>,
	pub(in crate::ietf::subscriber) producer: Option<track::Producer>,
	/// The origin request, until SUBSCRIBE_OK accepts it. Abort rejects this: the
	/// producer does not exist yet, and dropping the setup task would be `Dropped`.
	pub(in crate::ietf::subscriber) pending: Option<track::Request>,
	pub(in crate::ietf::subscriber) name: String,
	pub(in crate::ietf::subscriber) alias: Option<u64>,

	// The backfill this subscription asked for, and the rendezvous between its fetch
	// stream and the subgroup stream carrying the rest of the group.
	pub(in crate::ietf::subscriber) fill: kio::Producer<Fill>,

	// The broadcast this track was subscribed from. With the track name, it forms the
	// full track name, which is what decides whether a repeated
	// alias is the fatal collision (one alias, two tracks) or the legal sharing of an alias
	// across subscriptions.
	pub(in crate::ietf::subscriber) broadcast: Path,

	// Units and Object ID timing mode for this track's objects, from SUBSCRIBE_OK's
	// Track Properties. Default (untimed) until it arrives.
	pub(in crate::ietf::subscriber) timing: Option<Timescale>,
	pub(in crate::ietf::subscriber) fill_largest: Option<u64>,
	// Where the exact sent update's fill starts, and its last group unless it runs to the
	// answer's Largest Object. A snapshot below its start opens no fill stream.
	pub(in crate::ietf::subscriber) fill_range: Option<(ietf::Location, Option<u64>)>,

	// The joining FETCH or latest fill update's own request id, when one was sent.
	pub(in crate::ietf::subscriber) fetch_id: Option<RequestId>,
	// The last group a replaced fill failed to head. Its mid-group tail can still arrive
	// after a later fill settles, with the same hole at the front. A watermark rather than
	// every failed group, so repeated updates cannot grow it: a mid-group stream at or
	// below it can only be one already in flight before the update, so dropping it costs
	// at most a late group.
	pub(in crate::ietf::subscriber) headless_through: Option<u64>,

	// The data streams read so far, which PUBLISH_DONE's Stream Count is checked against.
	pub(in crate::ietf::subscriber) tail: kio::Producer<Tail>,
}

impl TrackState {
	pub(in crate::ietf::subscriber) fn fill_ok(&mut self, largest: Option<ietf::Location>) {
		if let Ok(mut fill) = self.fill.write()
			&& matches!(*fill, Fill::Requested)
		{
			self.fill_largest = largest.map(|largest| largest.group);
			*fill = if largest.is_some_and(|largest| {
				self.fill_range
					.is_none_or(|(start, _)| (start.group, start.object) <= (largest.group, largest.object))
			}) {
				Fill::Serving(self.timing)
			} else {
				Fill::Done
			};
		}
	}

	/// The groups a widening's fill owes, empty for a join's, which only heads one group.
	pub(in crate::ietf::subscriber) fn fill_groups(&self) -> std::ops::Range<u64> {
		match (self.fill_range, self.fill_largest) {
			(Some((start, end)), Some(largest)) => {
				start.group..end.map_or(largest, |end| end.min(largest)).saturating_add(1)
			}
			_ => 0..0,
		}
	}

	#[cfg(test)]
	pub(in crate::ietf::subscriber) fn new(
		producer: track::Producer,
		broadcast: Path,
		fill: kio::Producer<Fill>,
	) -> Self {
		let mut state = Self::pending(producer.name().to_owned(), broadcast, fill);
		state.producer = Some(producer);
		state
	}

	pub(in crate::ietf::subscriber) fn pending(name: String, broadcast: Path, fill: kio::Producer<Fill>) -> Self {
		Self {
			datagram: None,
			producer: None,
			pending: None,
			name,
			alias: None,
			broadcast,
			timing: None,
			fill_largest: None,
			fill_range: None,
			fill,
			fetch_id: None,
			headless_through: None,
			tail: Default::default(),
		}
	}
}

pub(super) struct BroadcastState {
	// The route announced into our origin for this namespace, post-charge: the newest
	// live advertisement's.
	pub(in crate::ietf::subscriber) route: crate::origin::RouteInfo,

	// Each live advertisement of the namespace with the route it describes, oldest first.
	// A publisher replacing its identity withdraws one advertisement and makes another, on
	// separate streams that can arrive in either order: the newest stands until it goes,
	// and an update to an older one changes nothing. Session draining lives on the active route.
	pub(in crate::ietf::subscriber) adverts: Vec<(u64, crate::origin::RouteInfo)>,

	// The served route: dropping it (and the serve task's clone) retracts the
	// route and rejects its queued requests. `None` while the session's limit holds
	// it back, though the peer still advertises it. With it, the slots it takes past `_slot`:
	// one for each place past the first it is filed at.
	pub(in crate::ietf::subscriber) dynamic: Option<(crate::origin::Claim, crate::session::Slot)>,

	// Bumped each time the route attaches, so a serve task outlived by a limit that
	// took the route away and gave it back ends rather than serve beside the new one.
	pub(in crate::ietf::subscriber) generation: u64,

	// How many of them their own request token authorized. While any is live the
	// namespace is exempt from the session's limit.
	pub(in crate::ietf::subscriber) tokens: usize,

	// Closes as the namespace is retracted, which closes every source minted under it.
	pub(in crate::ietf::subscriber) live: kio::Producer<()>,

	// Counts this namespace against the session's announce cap until it is retracted.
	pub(in crate::ietf::subscriber) _slot: crate::auth::Hold,
}

/// A namespace request and the authorization selected at dispatch.
pub(super) struct IncomingNamespace {
	pub(in crate::ietf::subscriber) msg: ietf::PublishNamespace,
	pub(in crate::ietf::subscriber) peer: cluster::Peer,
	pub(in crate::ietf::subscriber) gate: crate::auth::Gate,
}

/// What authorized one advertisement.
pub(super) enum Admit {
	/// The session, so the limit holds it back while it does not cover the namespace.
	/// Carries the announce slot its stream already took, when it took one.
	Session(Option<crate::auth::Hold>),
	/// Its own request token, which stands in for the limit. Carries the announce slot
	/// taken before verification, when the namespace was not attached yet.
	Token(Option<crate::auth::Hold>),
}

/// What admitted a PUBLISH_NAMESPACE: its own token's grant, if one did, and the announce
/// slot it took, which a re-attach reuses.
pub(super) struct Admission {
	pub(in crate::ietf::subscriber) grant: Option<crate::auth::RequestGrant>,
	pub(in crate::ietf::subscriber) slot: Option<crate::auth::Hold>,
}

impl Admission {
	/// How [`Subscriber::start_announce`] attaches it.
	pub(in crate::ietf::subscriber) fn admit(&self) -> Admit {
		match self.grant {
			Some(_) => Admit::Token(self.slot.clone()),
			None => Admit::Session(self.slot.clone()),
		}
	}
}

/// How a live advertisement ends, written once its route is released.
#[derive(Debug)]
pub(super) enum Withdraw {
	/// Nothing more to write: the peer withdrew it, or the stream ended.
	Done,
	/// Close our side and wait for the peer to read everything.
	Close,
	/// Refuse the request, then close.
	Reject(crate::auth::Refusal),
	/// Refuse an update, then cancel the advertisement.
	Cancel(crate::auth::Refusal),
}

/// What one advertisement said, once its parameters are resolved against the session.
pub(super) struct Advertised {
	/// The route it describes, with this link's price already charged. The prefix
	/// is stamped where the advertisement attaches (the namespace).
	pub(in crate::ietf::subscriber) route: crate::origin::RouteInfo,
}

/// One NAMESPACE a SUBSCRIBE_NAMESPACE stream holds, live on the wire until its
/// NAMESPACE_DONE whether or not its route is attached.
pub(super) struct Advertisement {
	/// Names its attached route to [`Subscriber::stop_announce`] and
	/// [`Subscriber::update_announce`]; `None` while it loops back through us or falls
	/// outside the scope.
	pub(in crate::ietf::subscriber) id: Option<u64>,
	/// Counts it against the session's announce cap until its NAMESPACE_DONE, attached or
	/// not; the namespace's route shares it rather than taking a second.
	pub(in crate::ietf::subscriber) slot: crate::auth::Hold,
}

/// What a PUBLISH_NAMESPACE stream advertises, kept current across its updates.
pub(super) struct Held {
	/// The MoQ Cluster parameters, which a REQUEST_UPDATE carries only when they change.
	pub(in crate::ietf::subscriber) cluster: Option<cluster::Advert>,
}

/// A joining request may be abandoned before it takes an ID. Once committed, the session
/// owns ending it on the wire.
pub(super) struct JoiningTask {
	pub(in crate::ietf::subscriber) work: Option<JoinFetch>,
	pub(in crate::ietf::subscriber) state: kio::Shared<JoiningState>,
	pub(in crate::ietf::subscriber) tasks: Tasks,
}

#[derive(Default)]
pub(super) struct JoiningState {
	pub(in crate::ietf::subscriber) committed: bool,
	pub(in crate::ietf::subscriber) cancelled: bool,
}

impl JoiningTask {
	/// Ready once the join is done with: `Err` when the head it owes is never coming.
	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Some(work) = self.work.as_mut() else {
			return Poll::Ready(Ok(()));
		};
		let res = ready!(work.poll(waiter));
		self.work = None;
		Poll::Ready(res)
	}
}

impl Drop for JoiningTask {
	fn drop(&mut self) {
		let committed = {
			let mut state = self.state.lock();
			state.cancelled = true;
			state.committed
		};
		if committed && let Some(mut work) = self.work.take() {
			// The session owns cancelling the request, including after the subscription
			// ends: closing it once its header is out, or resetting it while the peer's
			// send window still holds the header back.
			self.tasks
				.push(move |waiter: &kio::Waiter| work.poll(waiter).map(|_| ()));
		}
	}
}

pub(in crate::ietf) struct SubscriberConfig {
	/// The runtime that arms the track-alias and request-id timeouts.
	pub runtime: crate::clock::Deadlines,
	pub session: Transport,
	/// The origin into which remote broadcasts are inserted. Traffic stats are
	/// attributed through this handle: tag it with [`origin::Producer::with_stats`]
	/// first.
	pub origin: origin::Producer,
	pub control: Control,
	/// The node id this end assigned the peer, which every route the session lands is
	/// attributed to. See `Client::with_peer_node`.
	pub peer_node: crate::NodeId,
	/// What the peer declares in its SETUP, filled when that stream is read.
	pub peer_setup: peer::PeerSetup,
	/// Our own Hop ID, which an advertisement must not already contain.
	pub self_origin: crate::Hop,
	/// Local policy for what pulling from this peer costs, overriding whatever it
	/// declared in its SETUP. `None` charges the peer's declared price.
	pub cost: Option<u64>,
	pub version: Version,
	/// Runs the subscriber's work, starting with the task that follows `auth`'s limit.
	pub tasks: Tasks,
	/// Set once either side sends a GOAWAY; this session's routes then rank below every
	/// available route (draining), so a replacement session outranks it.
	pub going_away: crate::goaway::GoingAway,
	/// Our grant, which bounds what we subscribe to, and the session's limit, which bounds
	/// what the peer may publish to us.
	pub auth: crate::auth::Link,
	/// Namespaces the peer may have announced at once (`session::Limits::announces`).
	pub announces: crate::session::Slots,
	/// Tracks SUBSCRIBE_TRACKS lists to us at once (`session::Limits::tracks`).
	pub tracks: crate::session::Slots,
}

#[cfg(test)]
impl SubscriberConfig {
	/// An accepted session on the simulated clock, whose peer declared nothing and whose
	/// grant is unrestricted. Override a field to test it.
	pub fn test(session: Transport, origin: origin::Producer, version: Version, tasks: Tasks) -> Self {
		Self {
			runtime: crate::clock::sim(),
			session,
			origin,
			control: Control::new(false),
			peer_node: crate::NodeId::TEST_PEER,
			peer_setup: peer::PeerSetup::declared(peer::Peer::default()),
			self_origin: crate::Hop::new(1).unwrap(),
			cost: None,
			version,
			tasks,
			going_away: Default::default(),
			auth: crate::auth::Link::ietf(),
			announces: Default::default(),
			tracks: Default::default(),
		}
	}
}

#[derive(Clone)]
pub(in crate::ietf) struct Subscriber {
	// Scoped to a minted source on the clone that serves its requests.
	pub(in crate::ietf::subscriber) validity: crate::model::broadcast::RequestValidity,
	// Arms the track-alias and request-id timeouts.
	pub(in crate::ietf::subscriber) runtime: crate::clock::Deadlines,
	pub(in crate::ietf::subscriber) session: Transport,
	// Traffic stats are attributed through this tagged origin handle.
	pub(in crate::ietf::subscriber) origin: origin::Producer,
	pub(in crate::ietf::subscriber) control: Control,
	// The id the session assigned the peer: a fresh one per dialed or accepted session,
	// unless the caller pinned one with `with_peer_node`. Every route this session lands is attributed to it
	// (`RouteInfo::peer_node`), whatever the peer declares. It also names this link
	// for split-horizon (`Route.via`) when the peer declares none of its own (see
	// `session_route`): base moq-transport carries no hop ids, so a peer only has an
	// identity if it negotiated the MoQ Cluster extension.
	//
	// The assigned id stays local: it is never written into a hop chain, so a peer
	// that withheld an identity is not named on the wire.
	pub(in crate::ietf::subscriber) peer_node: crate::NodeId,
	// Our own Hop ID, which an advertisement must not already contain: one that does
	// looped back through us.
	pub(in crate::ietf::subscriber) self_origin: crate::Hop,
	// What the peer declared in its SETUP.
	pub(in crate::ietf::subscriber) peer_setup: peer::PeerSetup,
	// Local policy for what pulling from this peer costs, overriding whatever it
	// declared. See `cluster::link_cost`.
	pub(in crate::ietf::subscriber) cost: Option<u64>,
	// Check the recursive subscription graph once, before it nests inside driver tasks.
	pub(in crate::ietf::subscriber) state: Lock<crate::util::SendCell<State>>,
	pub(in crate::ietf::subscriber) tasks: Tasks,
	pub(in crate::ietf::subscriber) version: Version,
	// Set once either side sends a GOAWAY, or while the peer is stale; this session's routes then
	// rank below every available route (draining), so a replacement session outranks it.
	// Requests keep opening, deliberately past draft-22 section 9.2's SHOULD NOT: refusing
	// them would fail requests that land before the replacement is up.
	pub(in crate::ietf::subscriber) draining: crate::goaway::Draining,
	// Our grant: a subscription it stops covering is cancelled.
	pub(in crate::ietf::subscriber) auth: crate::auth::Link,
	// Namespaces the peer may have announced at once (`session::Limits::announces`).
	pub(in crate::ietf::subscriber) announces: crate::session::Slots,
	// Tracks SUBSCRIBE_TRACKS lists to us at once (`session::Limits::tracks`).
	pub(in crate::ietf::subscriber) tracks: crate::session::Slots,
	// What SUBSCRIBE_TRACKS lists of the peer's tracks.
	pub(in crate::ietf::subscriber) listings: Lock<tracks::Listings>,
}

/// One SUBSCRIBE_NAMESPACE on its stream.
pub(super) struct NamespaceRequest {
	pub(in crate::ietf::subscriber) stream: Stream<Transport, Version>,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	pub(in crate::ietf::subscriber) prefix: Path,
	/// Set once the request goes out.
	pub(in crate::ietf::subscriber) request_id: Option<RequestId>,
	/// The revision of the session credential it last carried, if it carried one.
	pub(in crate::ietf::subscriber) credential: Option<u64>,
	/// Whether a REQUEST_UPDATE renewing it awaits its answer.
	pub(in crate::ietf::subscriber) renewing: bool,
	/// The suffixes this stream advertised, with the advertisement each one holds, so a
	/// repeat is recognized as an update to it rather than a second one (which would
	/// leak the refcount).
	pub(in crate::ietf::subscriber) live: HashMap<Path, Advertisement>,
}

/// Resolve the subscription a data stream belongs to.
///
/// SUBSCRIBE_OK can be reordered behind the stream it describes, so an alias we have not
/// seen is worth waiting on briefly (draft-22 section 9.9). Three outcomes:
/// the subscription, `Error::Stream(StreamError::Cancel)` for an alias we retired, and `Error::Stream(StreamError::NotFound)`
/// once the wait expires without any binding at all.
pub(super) struct ResolveAlias {
	pub(in crate::ietf::subscriber) aliases: kio::Consumer<AliasTable>,
	pub(in crate::ietf::subscriber) alias: u64,
	pub(in crate::ietf::subscriber) timeout: crate::clock::Deadline,
}

impl ResolveAlias {
	pub(in crate::ietf::subscriber) fn new(
		runtime: &crate::clock::Deadlines,
		aliases: kio::Consumer<AliasTable>,
		alias: u64,
	) -> Self {
		Self {
			aliases,
			alias,
			timeout: crate::clock::Deadline::after(runtime, TRACK_ALIAS_TIMEOUT),
		}
	}

	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<RequestId, Error>> {
		let alias = self.alias;
		let resolved = self.aliases.poll(waiter, |aliases| match aliases.map.get(&alias) {
			Some(Alias::Active(request_id)) => Poll::Ready(Ok(*request_id)),
			// A subscription we already cancelled, whose publisher has not caught up with
			// our STOP_SENDING. Discard the group now rather than waiting out the timeout
			// for a binding that is never coming.
			Some(Alias::Retired) => Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			// Nothing reads a paused subscription, so its groups are refused.
			Some(Alias::Paused(_)) => Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			Some(Alias::Resuming(_)) | None if aliases.ended => {
				Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
			}
			Some(Alias::Resuming(_)) | None => Poll::Pending,
		});
		if let Poll::Ready(result) = resolved {
			return Poll::Ready(result.unwrap_or(Err(Error::Stream(crate::StreamError::Cancel))));
		}
		if self.timeout.poll(waiter).is_ready() {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
		}
		Poll::Pending
	}
}

/// Await [`ResolveAlias`].
#[cfg(test)]
pub(super) async fn resolve_track_alias(
	runtime: &crate::clock::Deadlines,
	aliases: kio::Consumer<AliasTable>,
	alias: u64,
) -> Result<RequestId, Error> {
	let mut resolve = ResolveAlias::new(runtime, aliases, alias);
	kio::wait(|waiter| resolve.poll(waiter)).await
}

impl Subscriber {
	/// Also starts the task that follows the session's limit.
	pub fn new(config: SubscriberConfig) -> Self {
		let this = Self {
			draining: crate::goaway::Draining::new(config.going_away, config.session.liveness()),
			runtime: config.runtime,
			session: config.session,
			origin: config.origin,
			control: config.control,
			peer_node: config.peer_node,
			self_origin: config.self_origin,
			peer_setup: config.peer_setup,
			cost: config.cost,
			state: Default::default(),
			tasks: config.tasks,
			version: config.version,
			auth: config.auth,
			announces: config.announces,
			tracks: config.tracks,
			listings: Default::default(),
			validity: Default::default(),
		};
		let limited = this.clone();
		let mut epoch = 0;
		this.tasks
			.push(move |waiter: &kio::Waiter| limited.poll_limit(&mut epoch, waiter));
		this
	}

	/// Follow the session's limit, holding back every namespace a new limit no longer
	/// covers, then attaching every withheld one it does.
	pub(in crate::ietf::subscriber) fn poll_limit(&self, epoch: &mut u64, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			// Read under the lock, so nothing applies a newer limit before this one is done.
			let mut state = self.state.lock();
			let permit = ready!(self.auth.poll_permit(crate::auth::Direction::Subscribe, epoch, waiter));
			self.withhold(&mut state, &permit);
			state.limit_epoch = *epoch;
			let mut attached = Vec::new();
			for (path, entry) in state.broadcasts.iter_mut() {
				if permit.within_limit(path.as_str())
					&& let Ok(Some(generation)) = self.reattach(path, entry)
				{
					attached.push((path.clone(), generation));
				}
			}
			drop(state);
			for (path, generation) in attached {
				self.serve_route(path, generation);
			}
		}
	}

	/// Hold back every namespace the session's limit no longer covers, once per limit.
	///
	/// Runs before anything takes a slot, so a limit that moves places between namespaces fits
	/// the cap whichever task sees it first. Costs nothing until the limit changes.
	pub(in crate::ietf::subscriber) fn release_excluded(&self, state: &mut State) {
		while let Poll::Ready(permit) = (self.auth).poll_permit(
			crate::auth::Direction::Subscribe,
			&mut state.limit_epoch,
			&kio::Waiter::noop(),
		) {
			self.withhold(state, &permit);
		}
	}

	/// Hold back every namespace `permit` does not cover, giving back the slots it took past
	/// its first. Tracks in flight end on their own gates, with `Unauthorized`.
	pub(in crate::ietf::subscriber) fn withhold(&self, state: &mut State, permit: &crate::auth::Permit) {
		for (path, entry) in state.broadcasts.iter_mut() {
			// A namespace its own request token authorized is exempt from the limit.
			if entry.tokens == 0 && entry.dynamic.is_some() && !permit.within_limit(path.as_str()) {
				tracing::info!(route = %crate::path::Rooted(self.origin.root(), path), "namespace no longer authorized");
				entry.dynamic = None;
				// Dropping the namespace's token closes every source minted under it.
				entry.live = Default::default();
			}
		}
	}

	/// Serve the requests beneath one attached namespace on its own task.
	pub(in crate::ietf::subscriber) fn serve_route(&self, path: Path, generation: u64) {
		// stop_announce is the authoritative remover: it drops the entry (retracting the
		// route) once the announce refcount hits zero, which is what ends the route, as does
		// a limit holding it back.
		self.tasks.push(RunRoute::new(self.clone(), path, generation));
	}

	/// End every active subscription with the error that ended the session.
	pub fn abort(&self, err: &Error) {
		self.state.lock().abort(err);
	}

	/// Settle waits for control state that cannot arrive on the closed transport,
	/// retaining known aliases and tracks until their buffered data is consumed.
	pub fn settle_control(&self) {
		let state = self.state.lock();
		if let Ok(mut aliases) = state.aliases.write() {
			aliases.ended = true;
		}
		for track in state.subscribes.values() {
			if let Ok(mut fill) = track.fill.write()
				&& matches!(*fill, Fill::Requested | Fill::Serving(_))
			{
				*fill = Fill::Done;
			}
		}
		for fetch in state.group_fetches.values() {
			if let Ok(mut fetch) = fetch.write()
				&& matches!(*fetch, GroupFetch::Pending)
			{
				*fetch = GroupFetch::Done;
			}
		}
	}

	/// Leave `alias` in the state a cancelled subscription leaves behind: bound to a
	/// subscription, then retired.
	///
	/// The alias table is private to this module and the loop that answers a group for a
	/// retired alias lives in `session.rs`, so this is what lets that loop be driven end to
	/// end from there.
	#[cfg(test)]
	pub(in crate::ietf) fn retire_alias(&self, alias: u64) {
		// Which request owned the alias does not matter, only that retirement follows the
		// same binding it does in production.
		const REQUEST_ID: RequestId = RequestId(0);

		let aliases = self.state.lock().aliases.clone();
		insert_track_alias(&aliases, alias, REQUEST_ID).expect("bind the alias");
		retire_track_alias(&aliases, alias, REQUEST_ID, &Path::default(), "track");
	}

	/// What the peer declared in its SETUP. See [`super::Publisher::peer`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub(in crate::ietf) fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<cluster::Peer> {
		self.peer_setup.poll_get(waiter).map(|peer| peer.cluster)
	}

	/// The announcing session's declared or assigned identity, for split-horizon.
	///
	/// Local selection state: it is stored as `Route.via` and never written into the
	/// hop chain, so an assigned id is not forwarded as a name for a peer that
	/// declined to give one.
	pub(in crate::ietf::subscriber) fn via(&self, peer: &cluster::Peer) -> crate::Hop {
		peer.identity().unwrap_or(self.peer_node.into())
	}

	/// The route for an advertisement that carries no path of its own.
	///
	/// Base moq-transport has no hops on the wire, so the chain is a single 0: the
	/// anonymous mark, forwarded unchanged. The session's assigned identity stays
	/// on `via` for split-horizon; putting it in the chain would publish a name for
	/// a peer that declined to give one.
	///
	/// The link is charged all the same. Such an advertisement carries no ROUTE_COST,
	/// which reads as 0, but the draft charges every advertisement for the direction it
	/// arrived over regardless. Skipping it would forward a paid upstream to
	/// cluster-aware peers as free and pull subscriptions onto the wrong relay.
	///
	/// It is charged only one hop, though the chain it stands for may be arbitrarily
	/// long: a peer that carries no hop ids hides its depth, so this route understates
	/// its true length. An anonymous route already ranks below every identified one,
	/// so that understatement cannot beat a real path. Price such a link with
	/// [`crate::Client::with_cost`] among other anonymous routes.
	pub(in crate::ietf::subscriber) fn session_route(&self, peer: &cluster::Peer) -> crate::origin::RouteInfo {
		let mut hops = crate::Hops::new();
		hops.push(crate::Hop::UNKNOWN)
			.expect("an empty hop chain has room for one entry");
		crate::origin::RouteInfo::new()
			.with_hops(hops)
			.with_via(self.via(peer))
			.with_peer_node(self.peer_node)
			// A peer without Cluster contributes only the arriving link price.
			.with_cost(crate::origin::Cost::UNKNOWN.charged(cluster::link_cost(self.cost, peer)))
	}

	/// The route an advertisement describes, or `None` when it must be discarded.
	///
	/// A negotiated peer supplies the path and cost, so the route is what the mesh
	/// actually knows: the full chain, and the accumulated cost plus this link's price.
	/// A received 0 stays 0. An advertisement whose path already contains our own Hop
	/// ID looped back, and neither forwarding it nor subscribing through it is safe.
	pub(in crate::ietf::subscriber) fn route(
		&self,
		advert: Option<&cluster::Advert>,
		peer: &cluster::Peer,
	) -> Option<Advertised> {
		let Some(advert) = advert else {
			return Some(Advertised {
				route: self.session_route(peer),
			});
		};

		if advert.loops(self.self_origin) || advert.hops.hops().len() > self.origin.max_hops().get() {
			return None;
		}

		Some(Advertised {
			route: advert
				.route(cluster::link_cost(self.cost, peer))
				.with_via(self.via(peer))
				.with_peer_node(self.peer_node),
		})
	}

	/// Bind the alias the publisher chose for this subscription.
	///
	/// Two failures, and only one of them is the session's. A publisher may hand the same
	/// alias to several subscriptions of one track, which draft-22 section 3.1.3 allows and
	/// expects the subscriber to demux by re-applying each subscription's filter. Ours are
	/// all LargestObject, so they are indistinguishable and we cannot: that costs the one
	/// subscription ([`StreamError::NotSupported`]). The same alias naming a *different* track is
	/// the collision section 11.1 makes fatal ([`Error::Duplicate`]).
	pub(in crate::ietf::subscriber) fn register_alias(&self, request_id: RequestId, alias: u64) -> Result<(), Error> {
		let mut state = self.state.lock();
		if !state.subscribes.contains_key(&request_id) {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}

		if let Err(err) = insert_track_alias(&state.aliases, alias, request_id) {
			return Err(match self.alias_names_same_track(&state, alias, request_id) {
				true => Error::Stream(crate::StreamError::NotSupported),
				false => err,
			});
		}

		state.subscribes.get_mut(&request_id).unwrap().alias = Some(alias);
		Ok(())
	}

	/// Move the alias the subscription with `request_id` is bound to into `to`.
	pub(in crate::ietf::subscriber) fn rebind_alias(&self, request_id: RequestId, to: Alias) {
		let state = self.state.lock();
		if let Some(alias) = state.subscribes.get(&request_id).and_then(|track| track.alias) {
			rebind_track_alias(&state.aliases, alias, request_id, to);
		}
	}

	/// Whether the subscription already holding `alias` is for the same full track name as
	/// `request_id`, making the repeat legal sharing rather than a collision.
	pub(in crate::ietf::subscriber) fn alias_names_same_track(
		&self,
		state: &State,
		alias: u64,
		request_id: RequestId,
	) -> bool {
		let aliases = state.aliases.read();
		let Some(holder) = aliases.map.get(&alias).and_then(|held| held.holder()) else {
			return false;
		};

		let (Some(held), Some(new)) = (state.subscribes.get(&holder), state.subscribes.get(&request_id)) else {
			return false;
		};
		held.broadcast == new.broadcast && held.name == new.name
	}

	/// Take the origin request back out of a subscription that is still setting up.
	pub(in crate::ietf::subscriber) fn take_pending(&self, request_id: RequestId) -> Option<track::Request> {
		self.state.lock().subscribes.get_mut(&request_id)?.pending.take()
	}

	/// The session credential a new request carries, and the revision it then holds for
	/// [`Self::poll_renewal`]: `None` for one that goes out without a token.
	pub(in crate::ietf::subscriber) fn credential(&self) -> (Option<RequestToken>, Option<u64>) {
		let mut seen = 0;
		let token = self.auth.carried(&mut seen);
		let held = token.is_some().then_some(seen);
		(token.map(RequestToken), held)
	}

	/// The session credential a request holding revision `held` renews with, once it changed:
	/// a previous-release acceptor renews only the request a token arrives on. A request that
	/// went out without one is never sent one, which such an acceptor refuses.
	pub(in crate::ietf::subscriber) fn poll_renewal(
		&self,
		held: &mut Option<u64>,
		waiter: &kio::Waiter,
	) -> Option<RequestToken> {
		let seen = held.as_mut()?;
		match self.auth.poll_carried(seen, waiter) {
			Poll::Ready(token) => token.map(RequestToken),
			Poll::Pending => None,
		}
	}

	pub(in crate::ietf::subscriber) fn remove_subscribe(&self, request_id: RequestId) -> Option<TrackState> {
		let mut state = self.state.lock();
		let track = state.subscribes.remove(&request_id)?;
		if let Some(fetch_id) = track.fetch_id {
			state.fetches.remove(&fetch_id);
		}
		if let Some(alias) = track.alias {
			retire_track_alias(&state.aliases, alias, request_id, &track.broadcast, &track.name);
		}
		// The subscription is over, so the tail a fill's head was waiting for is never
		// coming. A publisher's clean end already published the head, so what is left was
		// cut short by us or a failure: cancel it rather than drop the producer unfinished.
		if let Ok(mut fill) = track.fill.write() {
			fill.stop();
		}
		Some(track)
	}

	pub(in crate::ietf) fn stats(&self) -> &crate::stats::Session {
		self.origin.stats()
	}

	/// Send SUBSCRIBE_NAMESPACE for one prefix on a bidi stream, and read what it reports
	/// until the peer ends it or `live` closes: [`NamespaceSubscription`] awaited.
	#[cfg(test)]
	pub(in crate::ietf::subscriber) async fn run_subscribe_namespace(
		&mut self,
		stream: Stream<Transport, Version>,
		prefix: Path,
		snapshot: crate::model::Snapshot,
		live: kio::Consumer<()>,
	) -> Result<namespaces::Ended, Error> {
		let mut request = NamespaceSubscription::new(self.clone(), stream, prefix, snapshot, live);
		kio::wait(|waiter| request.poll(waiter)).await
	}

	/// Send the request and read its answers until either side ends it.
	pub(in crate::ietf::subscriber) fn poll_subscribe_namespace(
		&mut self,
		request: &mut NamespaceRequest,
		phase: &mut NamespacePhase,
		snapshot: &mut Option<crate::model::Snapshot>,
		live: &kio::Consumer<()>,
		waiter: &kio::Waiter,
	) -> Poll<Result<namespaces::Ended, Error>> {
		loop {
			match phase {
				NamespacePhase::Setup => {
					// Hidden namespaces are requested too, as on moq-lite: the session mirrors the
					// peer into the origin and each local reader opts in on its own. The parameter
					// fails decoding at a peer that doesn't know it, so it waits on the peer's SETUP
					// to say whether it does (MoQ Hidden).
					let declared = ready!(self.peer_setup.poll_get(waiter));
					let hidden = declared.hidden;
					let prefix = request.prefix.clone();

					let request_id = self.control.next_request_id();
					request.request_id = Some(request_id);
					let (token, credential) = self.credential();
					request.credential = credential;
					request.messages.carrying(&self.auth, credential);

					let msg = ietf::SubscribeNamespace {
						authorization_token: token,
						request_id,
						namespace: prefix.clone(),
						hidden,
					};
					// Flushed while waiting for the answer, so `live` closing still ends a request the
					// peer's send window holds back.
					request
						.stream
						.writer
						.buffer_message(ietf::SubscribeNamespace::ID, &msg)?;

					tracing::debug!(%prefix, "subscribe_namespace started");
					*phase = NamespacePhase::Answer { declared };
				}
				NamespacePhase::Answer { declared } => {
					let declared = *declared;
					// Read response
					let Some(framed) = ready!(Self::poll_namespace_message(request, live, waiter))? else {
						return Poll::Ready(Ok(namespaces::Ended::Local));
					};
					let super::request_stream::Framed(type_id, body) =
						framed.ok_or_else(|| request.messages.failed(Error::ProtocolViolation))?;
					let mut data = body.decoder(self.version);

					let count = match type_id {
						ietf::RequestOk::ID => ietf::RequestOk::decode_msg(&mut data, self.version)?.active,
						ietf::RequestError::ID => {
							let msg = ietf::RequestError::decode_msg(&mut data, self.version)?;
							request.messages.refused(msg.error_code);
							let err =
								request::from_code(msg.error_code, request::Kind::SubscribeNamespace, self.version);
							tracing::warn!(%err, reason = %msg.reason_phrase, "subscribe_namespace error");
							return Poll::Ready(Err(err));
						}
						_ => return Poll::Ready(Err(Error::UnexpectedMessage)),
					};

					tracing::debug!(prefix = %request.prefix, ?count, "subscribe_namespace ok");

					// MoQ Active Count says how many NAMESPACE messages make up the initial set.
					// Without it, the answer is the best boundary there is.
					if count.is_none()
						&& let Some(snapshot) = snapshot.take()
					{
						snapshot.land_unmarked();
					}
					let initial = count.unwrap_or(0);
					if initial == 0 {
						*snapshot = None;
					}

					// The extensions change the NAMESPACE encoding, so we can't parse one until
					// the peer's SETUP says whether it negotiated them, which it has by now.
					let peer = declared.cluster;
					*phase = NamespacePhase::Entries(Entries {
						negotiated: ietf::Negotiated {
							cluster: peer.negotiated(),
						},
						peer,
						initial,
						// Each entry routes into the origin, so a peer streaming them must not hold
						// the session's other tasks.
						budget: kio::coop::Budget::new(32),
					});
				}
				NamespacePhase::Entries(entries) => {
					return self.poll_namespace_entries(request, entries, snapshot, live, waiter);
				}
			}
		}
	}

	/// The next message on a SUBSCRIBE_NAMESPACE stream: `None` once `live` closes,
	/// `Some(None)` once the peer finishes the stream.
	pub(in crate::ietf::subscriber) fn poll_namespace_message(
		request: &mut NamespaceRequest,
		live: &kio::Consumer<()>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<Option<super::request_stream::Framed>>, Error>> {
		let NamespaceRequest { stream, messages, .. } = request;
		if live.poll_closed(waiter).is_ready() {
			return Poll::Ready(Ok(None));
		}
		ready!(stream.writer.poll_flush(waiter))?;
		messages
			.poll_next(&mut stream.reader, waiter)
			.map(|next| next.map(Some))
	}

	/// End a request the session ended, returning the wait for it to leave the wire, so an
	/// overlapping one can go out: a peer may refuse a prefix that overlaps one it still
	/// holds. `None` when there is nothing to wait on.
	///
	/// The stream closes (a FIN on draft-18, a reset on draft-22) and is read until the peer
	/// closes its half.
	pub(in crate::ietf::subscriber) fn unsubscribe_namespace(&self, request: NamespaceRequest) -> Option<Unsubscribe> {
		let NamespaceRequest {
			stream: Stream { mut writer, mut reader },
			messages,
			prefix,
			request_id,
			renewing,
			..
		} = request;
		// Nothing went out, so there is nothing to end.
		request_id?;
		// The request never reached the peer whole, so it holds nothing to wait on. A renewal
		// goes out only once the peer answered, so one still buffered leaves the request live there.
		if !writer.is_flushed() && !renewing {
			tracing::debug!(%prefix, "subscribe_namespace abandoned before it was sent");
			reader.abort(&Error::Stream(crate::StreamError::Cancel));
			writer.abort(&Error::Stream(crate::StreamError::Cancel));
			return None;
		}
		tracing::debug!(%prefix, "unsubscribe_namespace");

		// A FIN behind a renewal still buffered would cut it short, so that resets instead.
		let writer = match super::request_stream::fin_cancels(self.version) && writer.is_flushed() {
			true => {
				let _ = writer.finish();
				Some(writer)
			}
			false => {
				writer.abort(&Error::Stream(crate::StreamError::Cancel));
				None
			}
		};
		Some(Unsubscribe {
			session: self.session.clone(),
			_writer: writer,
			reader,
			messages,
			// A peer still streaming entries must not hold the session's other tasks.
			budget: kio::coop::Budget::new(32),
		})
	}

	/// Read NAMESPACE / NAMESPACE_DONE entries until either side ends the request.
	///
	/// `request.live` tracks the suffixes this stream has advertised, so a repeat is
	/// recognized as an update rather than a second advertisement, and the caller can
	/// release whatever is still held when the stream ends.
	pub(in crate::ietf::subscriber) fn poll_namespace_entries(
		&mut self,
		request: &mut NamespaceRequest,
		entries: &mut Entries,
		snapshot: &mut Option<crate::model::Snapshot>,
		live: &kio::Consumer<()>,
		waiter: &kio::Waiter,
	) -> Poll<Result<namespaces::Ended, Error>> {
		let Entries {
			peer,
			negotiated,
			initial,
			budget,
		} = entries;
		loop {
			ready!(budget.poll_yield(waiter));
			// Every counted NAMESPACE is in the origin by now, dropped ones included.
			if *initial == 0 {
				*snapshot = None;
			}
			// Renew the credential it holds, one update at a time.
			if !request.renewing
				&& let Some(token) = self.poll_renewal(&mut request.credential, waiter)
			{
				let update = ietf::SubscribeUpdate {
					request_id: self.control.next_request_id(),
					subscriber_priority: None,
					forward: None,
					filter: None,
					authorization_token: Some(token),
					new_group: None,
					fill: None,
				};
				request
					.stream
					.writer
					.buffer_message(ietf::SubscribeUpdate::ID, &update)?;
				request.messages.carrying(&self.auth, request.credential);
				request.renewing = true;
			}
			let super::request_stream::Framed(type_id, body) =
				match ready!(Self::poll_namespace_message(request, live, waiter))? {
					Some(Some(message)) => message,
					None => return Poll::Ready(Ok(namespaces::Ended::Local)),
					Some(None) => return Poll::Ready(Ok(namespaces::Ended::Peer)),
				};
			let prefix = &request.prefix;
			let live = &mut request.live;
			let mut data = body.decoder(self.version);

			match type_id {
				// The suffix is relative to the prefix we subscribed, which is itself
				// relative to our root -- so the join is too, which is what everything
				// below wants (`create_broadcast` joins the root itself).
				ietf::Namespace::ID => {
					let msg = ietf::Namespace::decode_body(&mut data, self.version, *negotiated)?;
					if !data.is_empty() {
						return Poll::Ready(Err(Error::WrongSize));
					}
					*initial = initial.saturating_sub(1);
					let path = prefix.join(&msg.suffix)?;
					let params = msg.params.unwrap_or_default();
					let held = match live.entry(path.clone()) {
						Entry::Occupied(entry) => entry.into_mut(),
						// The peer holds the namespace until its NAMESPACE_DONE whatever we make
						// of it, so it takes its announce slot before the decision.
						Entry::Vacant(entry) => entry.insert(Advertisement {
							id: None,
							slot: std::sync::Arc::new(self.acquire_announce(&mut self.state.lock())?),
						}),
					};
					let Some(advert) = self.route(params.cluster.as_ref(), peer) else {
						// Looped back through us: forwarding it would extend the loop and
						// subscribing through it would route us back to ourselves.
						//
						// An update replaces the advertisement it repeats, so a reflected
						// replacement retracts the route we were holding. Keeping it would
						// leave subscriptions on a path the peer no longer offers.
						//
						// The advertisement itself stays live on the wire.
						tracing::debug!(%path, "dropping reflected namespace");
						if let Some(id) = held.id.take() {
							let _ = self.stop_announce(path, id, false, false);
						}
						continue;
					};

					tracing::debug!(%path, hops = advert.route.hops.len(), cost = ?advert.route.cost, "namespace");
					match held.id {
						// A repeat replaces the advertisement atomically; nothing is torn
						// down merely because an update arrived.
						Some(id) => self.update_announce(path, id, advert)?,
						None => {
							match self.start_announce(path.clone(), advert, Admit::Session(Some(held.slot.clone()))) {
								Ok(id) => held.id = Some(id),
								// The interest names a pattern's literal head, so the peer
								// legitimately advertises namespaces beneath it that the
								// scope excludes; those are filtered here, not fatal.
								Err(Error::Stream(crate::StreamError::Unauthorized)) => {
									tracing::debug!(%path, "namespace outside the subscribe scope; ignoring");
								}
								// A name no broadcast may have, or one too deep beneath the session's
								// root, costs the peer only that namespace.
								Err(err @ (Error::Path(_) | Error::BoundsExceeded(_))) => {
									tracing::debug!(path = ?path.as_str(), %err, "namespace refused; ignoring");
								}
								Err(err) => return Poll::Ready(Err(err)),
							}
						}
					}
				}
				ietf::NamespaceDone::ID => {
					let msg = ietf::NamespaceDone::decode_msg(&mut data, self.version)?;
					let path = prefix.join(&msg.suffix)?;
					tracing::debug!(%path, "namespace_done");
					if let Some(id) = live.remove(&path).and_then(|held| held.id) {
						let _ = self.stop_announce(path, id, false, true);
					}
				}
				// The answer to a renewal. A refused one leaves the request to the peer, which
				// ends it if the credential it holds lapses.
				ietf::RequestOk::ID | ietf::RequestError::ID if request.renewing => {
					request.renewing = false;
					if type_id == ietf::RequestError::ID {
						let msg = ietf::RequestError::decode_msg(&mut data, self.version)?;
						request.messages.refused(msg.error_code);
						tracing::debug!(%prefix, reason = %msg.reason_phrase, "subscribe_namespace renewal refused");
					} else {
						ietf::RequestOk::decode_msg(&mut data, self.version)?;
					}
				}
				_ => {
					tracing::warn!(type_id, "unexpected message on subscribe_namespace stream");
					return Poll::Ready(Err(Error::UnexpectedMessage));
				}
			}
		}
	}
}

/// One SUBSCRIBE_NAMESPACE for one prefix on a bidi stream, read until the peer ends it or
/// `live` closes. The caller opens the stream, one per prefix.
///
/// A failure here is per-prefix, so the caller decides what it means for the
/// session: [`is_protocol_violation`] separates the peer's fault (fatal) from a
/// stream of ours that simply died (survivable).
///
/// `snapshot` holds the origin's announce consumers under the prefix short of
/// synced. It drops once the NAMESPACE messages MoQ Active Count promised are
/// in, on REQUEST_OK without the extension, or when no request goes out at all.
///
/// [`Ended::Local`](namespaces::Ended::Local) means `live` closed, and the request is
/// off the wire by the time it is ready.
pub(super) struct NamespaceSubscription {
	pub(in crate::ietf::subscriber) this: Subscriber,
	pub(in crate::ietf::subscriber) live: kio::Consumer<()>,
	state: NamespaceSubscriptionState,
}

pub(super) enum NamespaceSubscriptionState {
	/// Sending the request and reading what it reports.
	Running {
		request: NamespaceRequest,
		phase: NamespacePhase,
		snapshot: Option<crate::model::Snapshot>,
	},
	/// The session ended it: waiting for it to leave the wire.
	Leaving(Unsubscribe),
	Done,
}

/// How far a [`NamespaceSubscription`] has come.
pub(super) enum NamespacePhase {
	/// Waiting on the peer's SETUP, which says how to encode the request.
	Setup,
	/// The request is buffered, waiting on its answer.
	Answer { declared: peer::Peer },
	/// Reading NAMESPACE and NAMESPACE_DONE.
	Entries(Entries),
}

/// What reading a SUBSCRIBE_NAMESPACE's entries needs.
pub(super) struct Entries {
	pub(in crate::ietf::subscriber) peer: cluster::Peer,
	pub(in crate::ietf::subscriber) negotiated: ietf::Negotiated,
	/// NAMESPACE messages still owed before the first change, under MoQ Active Count.
	pub(in crate::ietf::subscriber) initial: u64,
	pub(in crate::ietf::subscriber) budget: kio::coop::Budget,
}

impl NamespaceSubscription {
	pub(in crate::ietf::subscriber) fn new(
		this: Subscriber,
		stream: Stream<Transport, Version>,
		prefix: Path,
		snapshot: crate::model::Snapshot,
		live: kio::Consumer<()>,
	) -> Self {
		let request = NamespaceRequest {
			stream: stream.with_stats(this.origin.stats()),
			messages: super::request_stream::Messages::new(this.session.clone()),
			prefix,
			request_id: None,
			credential: None,
			renewing: false,
			live: HashMap::new(),
		};
		Self {
			this,
			live,
			state: NamespaceSubscriptionState::Running {
				request,
				phase: NamespacePhase::Setup,
				snapshot: Some(snapshot),
			},
		}
	}

	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<namespaces::Ended, Error>> {
		loop {
			match &mut self.state {
				NamespaceSubscriptionState::Running {
					request,
					phase,
					snapshot,
				} => {
					let res = ready!(
						self.this
							.poll_subscribe_namespace(request, phase, snapshot, &self.live, waiter)
					);
					match (&res, snapshot.take()) {
						// This side ended it, so nothing waits on its answer.
						(Ok(namespaces::Ended::Local), snapshot) => drop(snapshot),
						(_, Some(snapshot)) => snapshot.land_unmarked(),
						(_, None) => {}
					}

					// The stream owns every advertisement it carried, so release them however it
					// ends: a clean close, a decode error, the peer resetting it, or the session
					// ending it. Without this each namespace keeps its refcount and the source never
					// detaches.
					for (path, advert) in std::mem::take(&mut request.live) {
						if let Some(id) = advert.id {
							let _ = self.this.stop_announce(path, id, false, false);
						}
					}

					let NamespaceSubscriptionState::Running { request, .. } =
						std::mem::replace(&mut self.state, NamespaceSubscriptionState::Done)
					else {
						unreachable!("matched above");
					};
					if let Ok(namespaces::Ended::Local) = res
						&& let Some(leaving) = self.this.unsubscribe_namespace(request)
					{
						self.state = NamespaceSubscriptionState::Leaving(leaving);
						continue;
					}
					return Poll::Ready(res);
				}
				NamespaceSubscriptionState::Leaving(leaving) => {
					ready!(leaving.poll(waiter));
					self.state = NamespaceSubscriptionState::Done;
					return Poll::Ready(Ok(namespaces::Ended::Local));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				NamespaceSubscriptionState::Done => panic!("NamespaceSubscription polled after it finished"),
			}
		}
	}
}

/// A request the session ended, read until the peer closes its half or the session ends.
pub(super) struct Unsubscribe {
	pub(in crate::ietf::subscriber) session: Transport,
	/// Kept until then, since dropping a finished writer resets it.
	pub(in crate::ietf::subscriber) _writer: Option<Writer<crate::transport::boxed::SendStream, Version>>,
	pub(in crate::ietf::subscriber) reader: Reader<crate::transport::boxed::RecvStream, Version>,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	pub(in crate::ietf::subscriber) budget: kio::coop::Budget,
}

impl Unsubscribe {
	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		loop {
			ready!(self.budget.poll_yield(waiter));
			match ready!(self.messages.poll_next(&mut self.reader, waiter)) {
				Ok(Some(_)) => continue,
				Ok(None) | Err(_) => return Poll::Ready(()),
			}
		}
	}
}

impl Subscriber {
	/// Handle an incoming bidi stream dispatched by the session.
	///
	/// `peer` is what the peer declared in its SETUP, which the dispatcher awaited once
	/// before accepting streams: PUBLISH_NAMESPACE cannot be parsed without knowing whether
	/// the MoQ Cluster extension is on.
	pub fn handle_stream(
		&mut self,
		id: u64,
		body: ietf::Body,
		stream: Stream<Transport, Version>,
		peer: cluster::Peer,
	) -> Result<crate::util::BoxTask, Error> {
		let this = self.clone();
		let mut data = body.decoder(this.version);
		let task: crate::util::BoxTask = match id {
			ietf::Publish::ID => {
				let msg = match ietf::Publish::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::Publish, err));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received publish");
				// Owned, since the task outlives the body it was read from.
				let msg = msg.into_owned();
				let mut serve = tracks::ServePublish::new(this, stream, msg);
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(serve.poll(waiter)) {
						tracing::debug!(%err, "publish stream error");
					}
					Poll::Ready(())
				})
			}
			ietf::PublishNamespace::ID => {
				// A negotiated session that omits HOP_PATH fails the decode here, which
				// the dispatcher turns into the protocol violation the draft requires.
				let negotiated = ietf::Negotiated {
					cluster: peer.negotiated(),
				};
				let msg = match ietf::PublishNamespace::decode_body(&mut data, this.version, negotiated) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::PublishNamespace, err));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received publish_namespace");
				let gate = crate::auth::Gate::new(
					this.auth.clone(),
					msg.track_namespace.clone(),
					crate::auth::Direction::Subscribe,
				);
				let incoming = IncomingNamespace { msg, peer, gate };
				let session = this.session.clone();
				let mut serve = ServePublishNamespace::new(this, stream, incoming);
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(serve.poll(waiter)) {
						// An advertisement update is decoded here rather than in the
						// dispatcher, so nothing else would surface a malformed one. The
						// cluster draft requires closing the session on those; a stream
						// the peer simply reset is not the peer's fault.
						if is_protocol_violation(&err) {
							session.close(
								super::error::to_session_code(&SessionError::from(&err)),
								err.to_string().as_ref(),
							);
						}
						tracing::debug!(%err, "publish_namespace stream error");
					}
					Poll::Ready(())
				})
			}
			_ => {
				tracing::warn!(id, "unexpected bidi stream type for subscriber");
				return Err(Error::UnexpectedStream);
			}
		};
		Ok(task)
	}

	/// Refuse a request whose AUTHORIZATION TOKEN repeats (section 8.9), which unlike any
	/// other decode error leaves the session open.
	pub(in crate::ietf::subscriber) fn reject_token(
		&self,
		stream: Stream<Transport, Version>,
		kind: request::Kind,
		err: DecodeError,
	) -> crate::util::BoxTask {
		let mut reject = super::token::rejection(stream, kind, err, self.version);
		Box::new(move |waiter: &kio::Waiter| {
			if let Err(err) = ready!(reject.poll(waiter)) {
				tracing::debug!(%err, "token refusal failed");
			}
			Poll::Ready(())
		})
	}

	/// Handle an incoming PUBLISH_NAMESPACE on its bidi stream.
	#[cfg(test)]
	pub(in crate::ietf::subscriber) async fn run_publish_namespace_stream(
		&mut self,
		stream: Stream<Transport, Version>,
		msg: ietf::PublishNamespace,
		peer: cluster::Peer,
	) -> Result<(), Error> {
		let gate = crate::auth::Gate::new(
			self.auth.clone(),
			msg.track_namespace.clone(),
			crate::auth::Direction::Subscribe,
		);
		let mut serve = ServePublishNamespace::new(self.clone(), stream, IncomingNamespace { msg, peer, gate });
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// [`PublishNamespaceUpdates`] awaited.
	#[cfg(test)]
	pub(in crate::ietf::subscriber) async fn run_publish_namespace_updates(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		path: &Path,
		held: Held,
		peer: cluster::Peer,
		attached: &mut Option<u64>,
		admission: Admission,
	) -> Result<Withdraw, Error> {
		let mut updates = PublishNamespaceUpdates::new(self, held, peer, admission);
		kio::wait(|waiter| updates.poll(waiter, self, stream, path, attached)).await
	}

	/// Retract an advertisement's route ahead of a withdrawal that waits on the peer, so a peer
	/// that stops reading cannot keep it routed. `attached` makes it once only. `ended` when
	/// the peer withdrew it, rather than the stream failing.
	pub(in crate::ietf::subscriber) fn release_announce(
		&mut self,
		path: &Path,
		attached: &mut Option<u64>,
		token: bool,
		ended: bool,
	) -> Result<(), Error> {
		if let Some(id) = attached.take() {
			self.stop_announce(path.clone(), id, token, ended)?;
		}
		Ok(())
	}

	/// Spend a peer's request ID, closing the session on one it already used.
	pub(in crate::ietf::subscriber) fn spend(&self, id: RequestId) -> Result<(), Error> {
		if let Err(err) = self.control.accept(id) {
			if matches!(err, Error::GoingAway) {
				return Err(err);
			}
			self.session.clone().close(
				super::error::to_session_code(&crate::SessionError::from(&err)),
				"invalid request ID",
			);
			return Err(err);
		}
		Ok(())
	}

	/// Buffer REQUEST_OK on the bidi stream.
	pub(in crate::ietf::subscriber) fn buffer_ok(&self, stream: &mut Stream<Transport, Version>) -> Result<(), Error> {
		stream.writer.buffer_message(
			ietf::RequestOk::ID,
			&ietf::RequestOk {
				largest: None,
				active: None,
			},
		)
	}

	/// Buffer the REQUEST_ERROR refusing a PUBLISH_NAMESPACE on the bidi stream that carries it.
	pub(in crate::ietf::subscriber) fn buffer_error(
		&self,
		stream: &mut Stream<Transport, Version>,
		err: &Error,
		reason: &str,
	) -> Result<(), Error> {
		super::request_stream::buffer_error(
			&mut stream.writer,
			request::Kind::PublishNamespace,
			err,
			reason,
			self.version,
		)
	}
}

/// Whether the session's limit stopped covering `path`, for an announce it admitted.
pub(super) fn poll_limited(
	auth: &crate::auth::Link,
	epoch: &mut u64,
	path: &Path,
	waiter: &kio::Waiter,
) -> Poll<crate::auth::Refusal> {
	let mut excluded = false;
	while let Poll::Ready(permit) = auth.poll_permit(crate::auth::Direction::Subscribe, epoch, waiter) {
		excluded = !permit.within_limit(path.as_str());
	}
	match excluded {
		true => Poll::Ready(crate::auth::Refusal {
			error: Error::Stream(crate::StreamError::Unauthorized),
			reason: crate::auth::unauthorized_reason(path),
		}),
		false => Poll::Pending,
	}
}

/// Serves an incoming PUBLISH_NAMESPACE on its bidi stream, from admitting it until its
/// advertisement ends on the wire.
pub(super) struct ServePublishNamespace {
	pub(in crate::ietf::subscriber) this: Subscriber,
	/// `None` once it is taken apart to end the request.
	pub(in crate::ietf::subscriber) stream: Option<Stream<Transport, Version>>,
	state: ServeNamespaceState,
}

pub(super) const SERVE_STREAM: &str = "the stream is only taken apart as the request ends";

pub(super) enum ServeNamespaceState {
	/// Not polled yet.
	Start(IncomingNamespace),
	/// Waiting on the verdict for the announce's own token.
	Verifying {
		live: Box<LiveAnnounce>,
		verdict: crate::auth::RequestVerdict,
	},
	/// Admitted, running under what admitted it until either ends.
	Live(Box<LiveAnnounce>),
	/// Ending with a closed stream, once what is buffered goes out when `flush` (failing if
	/// it cannot).
	Close {
		flush: bool,
	},
	/// Waiting for the peer to acknowledge the close, whatever comes of it.
	Closing {
		closing: Option<crate::coding::Closing<crate::transport::boxed::SendStream, Version>>,
		_reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	/// Delivering the last message, then ending with `result`.
	Deliver {
		deliver: super::request_stream::Deliver,
		result: Result<(), Error>,
	},
	Done,
}

/// An admitted PUBLISH_NAMESPACE: everything it does runs under what admitted it, its own
/// token's grant or the session's limit, either of which ending drops it wherever it waits.
pub(super) struct LiveAnnounce {
	pub(in crate::ietf::subscriber) path: Path,
	pub(in crate::ietf::subscriber) peer: cluster::Peer,
	pub(in crate::ietf::subscriber) slot: Option<crate::auth::Hold>,
	/// Taken when the route attaches.
	pub(in crate::ietf::subscriber) advert: Option<Advertised>,
	/// What the peer advertised, taken when the updates start.
	pub(in crate::ietf::subscriber) cluster: Option<cluster::Advert>,
	/// Its own token's grant, when one admitted it.
	pub(in crate::ietf::subscriber) grant: Option<crate::auth::RequestGrant>,
	/// Whether the session's limit covers it, as of `epoch`, when no token admitted it.
	pub(in crate::ietf::subscriber) epoch: u64,
	/// Says the route is up.
	pub(in crate::ietf::subscriber) attached: Option<u64>,
	/// Says the OK went out, which decides how the peer is told.
	pub(in crate::ietf::subscriber) acked: bool,
	pub(in crate::ietf::subscriber) step: LiveStep,
}

#[cfg_attr(
	target_pointer_width = "64",
	expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")
)]
pub(super) enum LiveStep {
	/// Attaching the route and answering.
	Attach,
	/// Flushing the answer.
	Ack,
	Updates(PublishNamespaceUpdates),
	/// Over, either way.
	Ended,
}

impl ServePublishNamespace {
	pub(in crate::ietf::subscriber) fn new(
		this: Subscriber,
		stream: Stream<Transport, Version>,
		incoming: IncomingNamespace,
	) -> Self {
		Self {
			this,
			stream: Some(stream),
			state: ServeNamespaceState::Start(incoming),
		}
	}

	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				ServeNamespaceState::Start(_) => {
					let ServeNamespaceState::Start(incoming) =
						std::mem::replace(&mut self.state, ServeNamespaceState::Done)
					else {
						unreachable!("matched above");
					};
					self.state = self.start(incoming)?;
				}
				ServeNamespaceState::Verifying { verdict, .. } => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					// The session closing or the peer withdrawing the announce withdraws the token.
					if self.this.session.poll_closed(waiter).is_ready()
						|| super::request_stream::poll_withdrawn(
							stream,
							super::request_stream::fin_cancels(self.this.version),
							waiter,
						)
						.is_ready()
					{
						self.state = ServeNamespaceState::Done;
						return Poll::Ready(Ok(()));
					}
					let verified = ready!(verdict.poll_grant(waiter));
					let ServeNamespaceState::Verifying { mut live, verdict } =
						std::mem::replace(&mut self.state, ServeNamespaceState::Done)
					else {
						unreachable!("matched above");
					};
					let admitted = crate::auth::RequestGrant::new(
						&self.this.runtime,
						verdict,
						verified,
						live.path.clone(),
						crate::auth::RequestKind::PublishNamespace,
						live.slot.clone(),
					);
					match admitted {
						Ok(grant) => {
							live.grant = Some(grant);
							self.state = ServeNamespaceState::Live(live);
						}
						Err(refusal) => {
							self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
							self.state = ServeNamespaceState::Close { flush: true };
						}
					}
				}
				ServeNamespaceState::Live(live) => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					// Polled first, so the announce never acts on authority that already ended.
					let ended = match &live.grant {
						Some(grant) => grant.poll_ended(waiter),
						None => poll_limited(&self.this.auth, &mut live.epoch, &live.path, waiter),
					};
					let lived = match ended {
						Poll::Ready(refusal) => Err(refusal),
						Poll::Pending => Ok(ready!(live.poll(&mut self.this, stream, waiter))),
					};
					// Whatever the body held goes with it, before the route does.
					live.step = LiveStep::Ended;

					// The route goes before anything waits on the peer, so a peer that stops reading
					// cannot keep it routed. A stream that detached mid-flight (a reflected update) has
					// nothing left to release.
					let token = live.grant.is_some();
					// Only the peer's own withdrawal ends the route; a failed stream loses it.
					let ended = matches!(lived, Ok(Ok(Withdraw::Done)));
					self.this
						.release_announce(&live.path, &mut live.attached, token, ended)?;

					let withdraw = match lived {
						Ok(withdraw) => withdraw?,
						Err(refusal) => {
							tracing::info!(path = %live.path, err = %refusal.error, reason = %refusal.reason, "announce no longer authorized");
							if !live.acked {
								self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
								self.state = ServeNamespaceState::Close { flush: true };
								continue;
							}
							// A lapsed token cancels the request, resetting what we send and stopping what we
							// read, so the publisher knows to announce again with a fresh one (moq-transport
							// sections 6.4.2.3 and 9.14). It takes any OK still buffered with it.
							if super::error::token_expired(&refusal.error) {
								let Stream { mut reader, writer } = self.stream.take().expect(SERVE_STREAM);
								reader.stop(super::error::EXPIRED_AUTH_TOKEN);
								writer.reset(super::error::EXPIRED_AUTH_TOKEN);
								self.state = ServeNamespaceState::Done;
								return Poll::Ready(Err(refusal.error));
							}
							// End the advertisement, leaving the session up: an OK cut short by the grant
							// ending is still buffered, and goes out ahead of the FIN.
							self.state = ServeNamespaceState::Deliver {
								deliver: super::request_stream::Deliver::new(),
								result: Err(refusal.error),
							};
							continue;
						}
					};
					self.state = match withdraw {
						Withdraw::Done => {
							self.state = ServeNamespaceState::Done;
							return Poll::Ready(Ok(()));
						}
						Withdraw::Close => ServeNamespaceState::Close { flush: false },
						Withdraw::Reject(refusal) => {
							self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
							ServeNamespaceState::Close { flush: true }
						}
						// Refused, then the advertisement ends, leaving the session up.
						Withdraw::Cancel(refusal) => {
							self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
							ServeNamespaceState::Deliver {
								deliver: super::request_stream::Deliver::new(),
								result: Ok(()),
							}
						}
					};
				}
				ServeNamespaceState::Close { flush } => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					if *flush {
						ready!(stream.writer.poll_flush(waiter))?;
					}
					let Stream { writer, reader } = self.stream.take().expect(SERVE_STREAM);
					self.state = ServeNamespaceState::Closing {
						closing: writer.closing().ok(),
						_reader: reader,
					};
				}
				ServeNamespaceState::Closing { closing, .. } => {
					if let Some(closing) = closing {
						let _ = ready!(closing.poll(waiter));
					}
					self.state = ServeNamespaceState::Done;
					return Poll::Ready(Ok(()));
				}
				ServeNamespaceState::Deliver { deliver, .. } => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					let delivered = ready!(deliver.poll(waiter, &mut stream.writer));
					let ServeNamespaceState::Deliver { result, .. } =
						std::mem::replace(&mut self.state, ServeNamespaceState::Done)
					else {
						unreachable!("matched above");
					};
					return Poll::Ready(delivered.and(result));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				ServeNamespaceState::Done => panic!("ServePublishNamespace polled after it finished"),
			}
		}
	}

	/// Decide what the request is owed before anything waits.
	pub(in crate::ietf::subscriber) fn start(
		&mut self,
		incoming: IncomingNamespace,
	) -> Result<ServeNamespaceState, Error> {
		let IncomingNamespace { msg, peer, gate } = incoming;
		let this = &mut self.this;
		let stream = self.stream.as_mut().expect(SERVE_STREAM);
		if let Some(error) = super::namespace::refusal(&msg.track_namespace, this.version) {
			stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
			return Ok(ServeNamespaceState::Deliver {
				deliver: super::request_stream::Deliver::new(),
				result: Ok(()),
			});
		}
		let path = msg.track_namespace.to_owned();

		// A path that already contains our own Hop ID looped back. Reject it rather
		// than attaching a source we would then have to route around.
		let Some(advert) = this.route(msg.params.cluster.as_ref(), &peer) else {
			tracing::debug!(%path, "dropping reflected publish_namespace");
			this.buffer_error(
				stream,
				&Error::Stream(crate::StreamError::Unroutable),
				"route loops through this relay",
			)?;
			return Ok(ServeNamespaceState::Close { flush: true });
		};

		// Our authorization of the peer (the limit) admits an announce without a token, and
		// refuses one it does not cover: the peer learns at once rather than publishing into
		// nothing, and re-announces once its limit widens. An AUTHORIZATION TOKEN on the
		// announce goes to the application to verify for this announce alone (MoQ
		// request-token), even where the limit covers it, and a verified one is exempt from the
		// limit while it lasts.
		let token = match &msg.authorization_token {
			Some(token) if gate.token_decides() => Some(token.0.clone()),
			_ => None,
		};
		if token.is_none() && !this.auth.within_limit(crate::auth::Direction::Subscribe, path.as_str()) {
			tracing::debug!(%path, "refusing publish_namespace outside the limit");
			let reason = crate::auth::unauthorized_reason(&path);
			this.buffer_error(stream, &Error::Stream(crate::StreamError::Unauthorized), &reason)?;
			return Ok(ServeNamespaceState::Close { flush: true });
		}
		let slot: Option<crate::auth::Hold> = Some({
			let mut state = this.state.lock();
			match state.broadcasts.get(&path) {
				Some(entry) => entry._slot.clone(),
				None => std::sync::Arc::new(this.acquire_announce(&mut state)?),
			}
		});
		let live = Box::new(LiveAnnounce {
			path,
			peer,
			slot,
			advert: Some(advert),
			cluster: msg.params.cluster,
			grant: None,
			epoch: 0,
			attached: None,
			acked: false,
			step: LiveStep::Attach,
		});
		Ok(match token {
			None => ServeNamespaceState::Live(live),
			Some(token) => {
				let verdict = gate.verify(token, live.slot.clone());
				ServeNamespaceState::Verifying { live, verdict }
			}
		})
	}
}

impl LiveAnnounce {
	/// Attach the route, answer, and follow the advertisement's updates until it ends,
	/// ready with how.
	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		this: &mut Subscriber,
		stream: &mut Stream<Transport, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Withdraw, Error>> {
		loop {
			match &mut self.step {
				LiveStep::Attach => {
					let advert = self.advert.take().expect("the route attaches once");
					let admit = match self.grant {
						Some(_) => Admit::Token(self.slot.clone()),
						None => Admit::Session(self.slot.clone()),
					};
					match this.start_announce(self.path.clone(), advert, admit) {
						Ok(id) => self.attached = Some(id),
						Err(err) => return Poll::Ready(Ok(Withdraw::Reject(err.into()))),
					}
					// Buffered whole before its first wait, so however this is dropped from here, the
					// advertisement can still end on the wire.
					self.acked = true;
					this.buffer_ok(stream)?;
					self.step = LiveStep::Ack;
				}
				LiveStep::Ack => {
					ready!(stream.writer.poll_flush(waiter))?;
					// An endpoint updates an advertisement with REQUEST_UPDATE on the stream that
					// already carries it, so keep reading until the stream closes.
					self.step = LiveStep::Updates(PublishNamespaceUpdates::new(
						this,
						Held {
							cluster: self.cluster.take(),
						},
						self.peer,
						Admission {
							grant: self.grant.clone(),
							slot: self.slot.clone(),
						},
					));
				}
				LiveStep::Updates(updates) => {
					return updates.poll(waiter, this, stream, &self.path, &mut self.attached);
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				LiveStep::Ended => panic!("LiveAnnounce polled after it ended"),
			}
		}
	}
}

/// Reads advertisement updates off a live PUBLISH_NAMESPACE stream until it closes, ready
/// with how it ends, which the caller writes once the route is released.
///
/// `held` is what the peer advertised, kept current because a REQUEST_UPDATE carries
/// only what changed. Each one is answered with REQUEST_OK, or REQUEST_ERROR and a
/// closed stream when it cannot be applied, which withdraws the advertisement
/// (moq-transport Section 9.5.1).
pub(super) struct PublishNamespaceUpdates {
	pub(in crate::ietf::subscriber) held: Option<cluster::Advert>,
	pub(in crate::ietf::subscriber) peer: cluster::Peer,
	pub(in crate::ietf::subscriber) admission: Admission,
	// A REQUEST_UPDATE carrying a fresh token refreshes the announce's request grant (MoQ
	// request-token); its verify is raced against the stream in the loop's single wait
	// (never a bare wait), so a peer ending the announce ends it whatever the acceptor
	// does, and the caller's guard ends it when the old grant does. Messages behind a
	// pending verdict wait in `renewal`, handled in order once it resolves.
	pub(in crate::ietf::subscriber) renewal: request_update::Renewal<(u64, ietf::Body)>,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	// Draft-22 only: the peer finished its send direction, which does not withdraw the
	// advertisement there, so stop reading and keep watching the writer.
	pub(in crate::ietf::subscriber) finished: bool,
	// Request IDs of updates queued behind a pending verdict, already spent.
	pub(in crate::ietf::subscriber) spent: std::collections::HashSet<RequestId>,
	// Each update re-routes in the origin and is answered, so a peer streaming them must
	// not hold the session's other tasks.
	pub(in crate::ietf::subscriber) budget: kio::coop::Budget,
	pub(in crate::ietf::subscriber) step: UpdateStep,
}

pub(super) enum UpdateStep {
	/// Taking the next update, queued or off the stream.
	Next,
	/// Flushing the REQUEST_OK that answered one.
	Ack,
	/// Our send direction closed on a draft where the peer's FIN does not withdraw the
	/// advertisement: waiting for its close to settle.
	Closed,
}

impl PublishNamespaceUpdates {
	pub(in crate::ietf::subscriber) fn new(
		this: &Subscriber,
		held: Held,
		peer: cluster::Peer,
		admission: Admission,
	) -> Self {
		Self {
			held: held.cluster,
			peer,
			admission,
			renewal: request_update::Renewal::default(),
			messages: super::request_stream::Messages::new(this.session.clone()),
			finished: false,
			spent: std::collections::HashSet::new(),
			budget: kio::coop::Budget::new(32),
			step: UpdateStep::Next,
		}
	}

	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &mut Subscriber,
		stream: &mut Stream<Transport, Version>,
		path: &Path,
		attached: &mut Option<u64>,
	) -> Poll<Result<Withdraw, Error>> {
		// What one turn of the loop resolved to.
		enum Turn {
			// A whole message off the stream, or one drained from the queue.
			Message(u64, ietf::Body),
			// The peer finished its send direction.
			Fin,
			// Our send direction closed (the peer stopped reading or reset it).
			WriterClosed(Result<(), Error>),
			// The read failed.
			Failed(Error),
			// A pending renewal's verdict resolved, for the update with this request id.
			Renewal(request_update::Verdict),
		}

		let Self {
			held,
			peer,
			admission,
			renewal,
			messages,
			finished,
			spent,
			budget,
			step,
		} = self;
		let token_grant = &admission.grant;
		loop {
			match step {
				UpdateStep::Next => {}
				UpdateStep::Ack => {
					ready!(stream.writer.poll_flush(waiter))?;
					*step = UpdateStep::Next;
					continue;
				}
				UpdateStep::Closed => {
					ready!(stream.writer.poll_closed(waiter))?;
					return Poll::Ready(Ok(Withdraw::Done));
				}
			}

			ready!(budget.poll_yield(waiter));
			// Handle one buffered update before reading the next, so answers stay in order.
			let turn = if let Some((id, body)) = renewal.next() {
				Turn::Message(id, body)
			} else if let Poll::Ready(result) = stream.writer.poll_closed(waiter) {
				Turn::WriterClosed(result)
			} else if let Poll::Ready(renewed) = renewal.poll(waiter) {
				Turn::Renewal(renewed)
			} else if *finished {
				return Poll::Pending;
			} else {
				// Keep reading while a verdict is pending, so a withdrawal still ends the
				// announce: a buffered update must not mask a later terminal.
				match ready!(messages.poll_next(&mut stream.reader, waiter)) {
					Ok(Some(super::request_stream::Framed(id, body))) => Turn::Message(id, body),
					Ok(None) => Turn::Fin,
					Err(err) => Turn::Failed(err),
				}
			};

			let (type_id, body) = match turn {
				// A non-terminal message read while a verdict is pending waits for it.
				Turn::Message(id, body) if renewal.pending() => {
					if id == ietf::PublishNamespaceUpdate::ID {
						// Its request ID is spent on arrival, so one dropped with the queue still moves
						// GOAWAY's cutoff past it.
						let update_id = ietf::RequestId::decode(&mut body.decoder(this.version), this.version)?;
						if let Err(err) = this.spend(update_id) {
							if matches!(err, Error::GoingAway) {
								return Poll::Ready(Ok(Withdraw::Cancel(crate::auth::Refusal {
									error: err,
									reason: "going away".to_string(),
								})));
							}
							return Poll::Ready(Err(err));
						}
						spent.insert(update_id);
					}
					// End this announce, never the session.
					match renewal.queue((id, body)) {
						Ok(()) => continue,
						Err(request_update::Overflow) => return Poll::Ready(Ok(Withdraw::Close)),
					}
				}
				Turn::Message(id, body) => (id, body),
				Turn::Fin => {
					if super::request_stream::fin_cancels(this.version) {
						return Poll::Ready(Ok(Withdraw::Done));
					}
					// The advertisement outlives the peer's send direction.
					*finished = true;
					continue;
				}
				// Already finished: the advertisement outlived the peer's send direction until now.
				Turn::WriterClosed(result) if *finished => return Poll::Ready(result.map(|()| Withdraw::Done)),
				Turn::WriterClosed(result) => {
					stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					result?;
					if !super::request_stream::fin_cancels(this.version) {
						*step = UpdateStep::Closed;
						continue;
					}
					return Poll::Ready(Ok(Withdraw::Done));
				}
				Turn::Failed(err) => return Poll::Ready(Err(err)),
				Turn::Renewal(request_update::Verdict { verdict, grant: res }) => {
					// Only a token-authorized announce starts a renewal.
					let rg = token_grant.as_ref().expect("a renewal without a request grant");
					// On accept the old grant is dropped and the deadline re-armed (REQUEST_OK).
					let Err(refusal) = rg.renew(verdict, res) else {
						this.buffer_ok(stream)?;
						*step = UpdateStep::Ack;
						continue;
					};
					// Per draft-18 section 10.9.1, a refused or uncovered
					// renewal ends only this announce. Answer REQUEST_ERROR, then close the stream;
					// the session stays up and the old grant does not survive.
					return Poll::Ready(Ok(Withdraw::Cancel(refusal)));
				}
			};

			if type_id != ietf::PublishNamespaceUpdate::ID {
				// A repeated PUBLISH_NAMESPACE lands here too: a second request on the
				// stream is the base draft's duplicate request ID.
				tracing::warn!(type_id, "unexpected message on publish_namespace stream");
				return Poll::Ready(Err(Error::UnexpectedMessage));
			}

			let mut data = body.decoder(this.version);

			// An update spends its own request ID, even one refused below. A queued one was
			// spent when it arrived.
			let update_id = ietf::RequestId::decode(&mut body.decoder(this.version), this.version)?;
			if !spent.remove(&update_id)
				&& let Err(err) = this.spend(update_id)
			{
				if matches!(err, Error::GoingAway) {
					return Poll::Ready(Ok(Withdraw::Cancel(crate::auth::Refusal {
						error: err,
						reason: "going away".to_string(),
					})));
				}
				return Poll::Ready(Err(err));
			}
			let msg = match ietf::PublishNamespaceUpdate::decode_msg(&mut data, this.version) {
				// A token refusal rejects the update, which withdraws the advertisement as
				// any refused update does.
				Err(err) if super::token::refuses_request(&err) => {
					// Junk after the fields is fatal, which a token refusal must not hide.
					if !data.is_empty() {
						return Poll::Ready(Err(Error::WrongSize));
					}
					let refusal = crate::auth::Refusal {
						reason: super::token::reason(&err).to_string(),
						error: Error::Decode(err),
					};
					return Poll::Ready(Ok(Withdraw::Cancel(refusal)));
				}
				msg => msg?,
			};
			// Junk inside the declared size would otherwise be applied silently, which
			// is the one decode path that skipped the check the others make.
			if !data.is_empty() {
				return Poll::Ready(Err(Error::WrongSize));
			}

			// Cluster parameters and a token renewal can ride the same update, so apply the
			// routing first, for every update that carries it, before dealing with the token.
			// A different original publisher applies in place too: the origin drains what the
			// old one already serves and never splices the two. The parameters mean nothing on a
			// session that negotiated no extension, so they are ignored there.
			let carries_cluster = held.is_some() && (msg.hops.is_some() || msg.cost.is_some());
			*held = held.as_ref().map(|current| msg.apply(current));

			// Re-route only when the update actually changes the route (an omitted parameter
			// keeps its value, so a token-only update leaves it untouched). A path that now runs
			// through us is unusable, so detach rather than keep serving it; reading continues,
			// since this stream is the advertisement's only channel and a later clean path
			// arrives here or nowhere. Ending the stream is not ours to do: a peer MAY
			// legitimately send a path carrying our Hop ID when a redundant sibling shares it.
			let applied: Result<(), Error> = match carries_cluster {
				true => match this.route(held.as_ref(), peer) {
					None => {
						if let Some(id) = attached.take() {
							tracing::debug!(%path, "publish_namespace now loops back; detaching");
							let _ = this.stop_announce(path.clone(), id, token_grant.is_some(), false);
						}
						Ok(())
					}
					Some(advert) => {
						tracing::debug!(%path, hops = advert.route.hops.len(), cost = ?advert.route.cost, "publish_namespace update");
						match *attached {
							Some(id) => this.update_announce(path.clone(), id, advert),
							// Re-attach: a clean path replaced the reflected one we detached from.
							None => {
								// The grant still holds the slot it was admitted with, so reuse it.
								this.start_announce(path.clone(), advert, admission.admit())
									.map(|id| *attached = Some(id))
							}
						}
					}
				},
				false => Ok(()),
			};

			// An unroutable apply withdraws the announce whether or not a token also rides it.
			// The close is the withdrawal.
			if let Err(err) = applied {
				tracing::warn!(%path, %err, "publish_namespace update refused");
				return Poll::Ready(Ok(Withdraw::Reject(err.into())));
			}

			// A REQUEST_UPDATE carrying a fresh token refreshes the announce's request grant
			// (MoQ request-token), when the announce is token-authorized. The verify is not
			// waited on here: it becomes the pending renewal raced against the deadline above.
			// The routing above is already applied, so the renewal's answer (written when its
			// verdict resolves) is this update's single response, cluster parameters included.
			if let Some(token) = msg
				.authorization_token
				.filter(|_| this.auth.token_decides(crate::auth::Direction::Subscribe))
			{
				let Some(grant) = &token_grant else {
					// An announce is admitted by the session or by a token, and that never
					// changes, so a token here is refused rather than taken unread.
					return Poll::Ready(Ok(Withdraw::Cancel(crate::auth::Refusal {
						error: Error::Stream(crate::StreamError::NotSupported),
						reason: "AUTHORIZATION TOKEN on an announce admitted without one".to_string(),
					})));
				};
				renewal.verify(grant.verify_renewal(&this.auth, token.0));
				continue;
			}

			// No token rides this update: acknowledge it now.
			this.buffer_ok(stream)?;
			*step = UpdateStep::Ack;
		}
	}
}
