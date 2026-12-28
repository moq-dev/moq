use super::*;
#[cfg(test)]
use crate::model::ProduceTest as _;

pub(in super::super) struct SubscriberConfig {
	/// The link the session runs over, when it does.
	pub link: Option<Arc<super::super::link::Rights>>,
	pub runtime: crate::clock::Deadlines,
	pub session: Transport,
	/// The origin into which remote broadcasts are inserted. Traffic stats are
	/// attributed through this handle: tag it with [`origin::Producer::with_stats`]
	/// first.
	pub origin: origin::Producer,
	/// Receiver-side bandwidth producer for PROBE feedback. None disables the
	/// feature (used by versions that don't carry probe streams).
	pub recv_bandwidth: Option<bandwidth::Producer>,
	pub version: Version,
	/// Shared slot for the peer's SETUP (lite-05+). Written when the peer's Setup
	/// stream is read; the probe stream waits on it before opening.
	pub peer_setup: super::super::PeerSetup,
	/// The node id this end assigned the peer, which `Session::peer_node` reports: every
	/// route the session lands is attributed to it, and it stands in for split horizon
	/// wherever the peer declares no id of its own. See `Client::with_peer_node`.
	pub peer_node: crate::NodeId,
	/// Local policy for what pulling from this peer costs, overriding whatever it
	/// declared in its SETUP. `None` charges the peer's declared price.
	pub cost: Option<u64>,
	/// Set once either side sends a GOAWAY; this session's routes then rank below every
	/// available route (draining), so a replacement session outranks it.
	pub going_away: crate::goaway::GoingAway,
	/// Our tokens' grants: a subscription the union stops covering is cancelled.
	pub auth: crate::auth::Link,
	/// Broadcasts the peer may have announced at once (`session::Limits::announces`).
	pub announces: crate::session::Slots,
	/// Bytes of path the peer's lite-07 claims may name at once
	/// (`session::Limits::announce_bytes`).
	pub announce_bytes: crate::session::Slots,
	/// Tracks the peer's TRACKS listings may hold at once (`session::Limits::tracks`).
	pub tracks: crate::session::Slots,
	/// The viewers whose sum the PROBE stream sends as its target.
	pub viewers: bandwidth::Viewers,
}

#[cfg(test)]
impl SubscriberConfig {
	/// A session on the simulated clock with an origin of its own and no limits, for tests to
	/// override.
	pub(super) fn test(session: impl crate::transport::poll::Boxable, version: Version) -> Self {
		Self {
			link: None,
			runtime: crate::clock::sim(),
			session: Transport::new(session),
			origin: origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			recv_bandwidth: None,
			version,
			peer_setup: super::super::PeerSetup::new(false, crate::transport::Address::Setup),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			tracks: Default::default(),
			viewers: Default::default(),
		}
	}
}

/// A session's subscriber half, a handle every machine and track holds its own clone of.
///
/// The session state is shared by every source. Only the legacy datagram map is source-specific.
#[derive(Clone)]
pub(in super::super) struct Subscriber {
	shared: Arc<Shared>,
	/// Lite-05/06 carry both kinds on one SUBSCRIBE. Direct and announced
	/// sources can coexist at the same path, so each source owns its own map.
	pub(super) legacy_datagrams: Lock<HashMap<String, DatagramEntry>>,
}

#[derive(Clone)]
pub(super) struct LegacyTarget {
	pub(super) tracks: Lock<HashMap<String, DatagramEntry>>,
	pub(super) name: String,
}

impl LegacyTarget {
	pub(super) fn remove(&self, producer: &datagram::Producer) {
		let mut tracks = self.tracks.lock();
		if tracks
			.get(&self.name)
			.is_some_and(|entry| entry.producer.is_clone(producer))
		{
			tracks.remove(&self.name);
		}
	}
}

impl std::ops::Deref for Subscriber {
	type Target = Shared;

	fn deref(&self) -> &Shared {
		&self.shared
	}
}

/// Tests set fields on a subscriber they have not cloned yet.
#[cfg(test)]
impl std::ops::DerefMut for Subscriber {
	fn deref_mut(&mut self) -> &mut Shared {
		Arc::get_mut(&mut self.shared).expect("a test configures its subscriber before cloning it")
	}
}

pub(in super::super) struct Shared {
	pub(super) link: Option<Arc<super::super::link::Rights>>,
	pub(super) runtime: crate::clock::Deadlines,
	pub(super) session: Transport,

	pub(super) origin: origin::Producer,
	pub(super) recv_bandwidth: Option<bandwidth::Producer>,
	// Session-level origin id shared with the Publisher. Used to drop reflected
	// announces: any incoming announce whose hop chain already passed through us
	// has looped, so it is neither used as a route nor forwarded. On lite-04/05
	// we also ask the peer to filter them out (AnnounceRequest.exclude_hop) so
	// they never hit the wire, but this check is what makes it correct.
	pub(super) self_origin: crate::Hop,
	// The origin stored as `Route.via` for broadcasts from versions that don't
	// carry real hop ids on the wire (Lite01/02/03), and for a peer that reports
	// 0 in AnnounceOk. Lite03 placeholders stay 0 and count as anonymous.
	//
	// This is the peer's assigned node id: a fresh id per dialed or accepted session, so
	// its routes are distinguishable from another session's, unless the caller pinned a
	// stable one with `with_peer_node`. It stays local and is never written into a hop
	// chain.
	//
	// Every route this session lands is attributed to it (`RouteInfo::peer_node`),
	// whatever the peer declares, so the answer is the same on every version.
	pub(super) peer_node: crate::NodeId,
	pub(super) subscribes: Lock<HashMap<u64, TrackEntry>>,
	/// Lite-07: which of [`Self::subscribes`] continue one another.
	pub(super) handovers: Handovers,
	/// Groups to copy between those, drained by the driver.
	pub(super) pumps: kio::Queue<Pump>,
	/// The datagram tracks subscribed upstream, by Subscribe ID, once their datagrams can be
	/// read.
	pub(super) datagrams: Lock<HashMap<u64, DatagramEntry>>,
	/// The datagram tracks ended, and on lite-05/06 the subscriptions carrying them, while the
	/// driver routes the datagrams received with their end; see [`Self::end_datagrams`].
	pub(super) datagram_ends: Lock<DatagramEnds>,
	/// Datagrams received for a subscription with no datagram track, which
	/// [`crate::session::Stats::datagrams_unrouted`] reports.
	pub(in super::super) datagrams_unrouted: Arc<atomic::AtomicU64>,
	/// Why this session ended, once it has. A track still waiting on TRACK_INFO has no
	/// copy in [`Self::subscribes`], so dropping its request reads this instead of
	/// becoming [`Error::Dropped`].
	pub(super) ended: Lock<Option<Error>>,
	pub(super) next_id: Arc<atomic::AtomicU64>,
	/// Lite-07: what the tails of [`Self::subscribes`] hold together.
	pub(super) budget: tail::Budget,
	pub(super) version: Version,
	/// The peer's advertised SETUP (lite-05+), set when its Setup stream is read.
	pub(super) peer_setup: super::super::PeerSetup,
	/// GROUP streams parked until the peer's SETUP says how to read their header.
	pub(super) setup_waits: Arc<atomic::AtomicUsize>,
	/// GROUP streams parked until their subscription's TRACK_INFO says how to read them.
	pub(super) park_waits: Arc<atomic::AtomicUsize>,
	/// Local policy overriding the peer's declared egress price. See `poll_link_cost`.
	cost: Option<u64>,
	/// Sources minted by the announce half, drained by the driver into
	/// [`SourceServe`] machines.
	pub(super) sources: kio::Queue<MintedSource>,
	/// Direct unannounced broadcasts requested through [`crate::Session::consume_broadcast`].
	pub(in super::super) direct: kio::Queue<crate::session::DirectRequest>,
	/// Lite-07: the Announce Streams the peer opened, for the route layer to read. It
	/// allows the peer one. Boxed, since the queue keeps room for several once it held one.
	pub(super) announce_streams: kio::Queue<Box<route_stream::Reader>>,
	/// Whether this session's routes rank as draining: either side sent a GOAWAY, or the peer is stale.
	pub(super) draining: crate::goaway::Draining,
	pub(super) auth: crate::auth::Link,
	/// Broadcasts the peer may have announced at once (`session::Limits::announces`).
	pub(super) announces: crate::session::Slots,
	/// Bytes of path the peer's lite-07 claims may name at once.
	pub(super) announce_bytes: crate::session::Slots,
	/// Tracks the peer's TRACKS listings may hold at once (`session::Limits::tracks`).
	pub(super) tracks: crate::session::Slots,
	/// The viewers whose sum the PROBE stream sends as its target.
	pub(super) viewers: bandwidth::Viewers,
	/// The identities minted for the paths the peer advertises without one, shared by the
	/// announce streams.
	pub(super) minted: Minted,
}

/// The identity a session minted for each path a peer advertises without one (every
/// version before lite-07), shared by its announce streams: a peer serves one broadcast at
/// a path at a time, so the path advertised on two streams at once is one stream. The peer
/// ending it on any stream retires its identity, so the next advertisement is a new stream
/// with a fresh one, even while a lagging stream still holds the old: holders alone cannot
/// tell a replacement from continuity. A stream closing only lets go of it.
#[derive(Clone, Default)]
pub(super) struct Minted(Lock<HashMap<Path, (crate::Identity, usize)>>);

impl Minted {
	pub(super) fn acquire(&self, path: &Path) -> crate::Identity {
		let mut minted = self.0.lock();
		let (identity, holders) = minted
			.entry(path.clone())
			.or_insert_with(|| (crate::identity::minted(), 0));
		*holders += 1;
		identity.clone()
	}

	/// Let go of `identity`, retiring it if the peer `ended` its advertisement. A no-op once
	/// another stream's end retired it.
	pub(super) fn release(&self, path: &Path, identity: &crate::Identity, ended: bool) {
		let mut minted = self.0.lock();
		let Some((current, holders)) = minted.get_mut(path) else {
			return;
		};
		if current != identity {
			return;
		}
		*holders -= 1;
		if ended || *holders == 0 {
			minted.remove(path);
		}
	}
}

/// A datagram track subscribed upstream, whose datagrams the session routes to it.
pub(super) struct DatagramEntry {
	pub(super) producer: datagram::Producer,
	/// The units of every datagram Timestamp on the wire, or `None` when they carry none.
	pub(super) timescale: Option<Timescale>,
}

/// What the sources ended, applied once the driver read the datagrams queued with it.
#[derive(Default)]
pub(super) struct DatagramEnds {
	/// Lite-07: the datagram tracks the publisher finished, by Subscribe ID.
	pub(super) tracks: Vec<(u64, datagram::Producer)>,
	/// Lite-05/06: the datagram tracks whose stream track finished, by broadcast and name.
	pub(super) shared: Vec<(LegacyTarget, datagram::Producer)>,
	/// Lite-05/06: the subscriptions finished, by Subscribe ID, with the broadcast and name
	/// whose datagram track takes their datagrams.
	subscribes: Vec<(u64, LegacyTarget)>,
	/// Closed once these ends apply. Each serve that queued one keeps its stream until then, so
	/// the peer's stream credit bounds what a datagram flood can leave queued.
	pub(super) applied: kio::Producer<()>,
}

/// Where an active subscription routes incoming GROUP streams.
pub(super) enum TrackTarget {
	/// Registered before `TRACK_INFO` lands; incoming groups park until ready.
	Pending,
	/// A track copy fed by a normal or recovery `SUBSCRIBE`.
	Copy(Accepted),
	/// Lite-07: a single-group bounded fill served via one-shot `SUBSCRIBE`.
	Fill(FillTarget),
}

pub(super) struct TrackEntry {
	/// Where the subscription's groups go, once ready.
	pub(super) target: TrackTarget,
	/// Lite-07: group keys capped mid-group by a `Position` End on this subscription, so a bare
	/// FIN without `GROUP_END` marks them back-cut. Holds only those whose stream may still
	/// arrive or end (see [`Self::mark_capped`]). One another subscription counts on, named here,
	/// runs past the cap while that one lives.
	pub(super) capped: BTreeMap<u64, Option<u64>>,
	/// The group streams that arrived before the copy, while any wait. Parked groups hold
	/// group writers, which reach the whole track model: the cell proves `Send` once here, so
	/// the session driver's proof stays within the default recursion limit.
	pub(super) parked: Option<kio::Producer<SendCell<Parked>>>,
	/// The groups received so far, so the subscription's end can wait for the ones owed.
	pub(super) tail: kio::Producer<Tail>,
	/// Lite-05/06: where the feed starts, from SUBSCRIBE_START.
	start: Option<u64>,
	/// Lite-05/06: the first group header, which says where the live feed is.
	first: Option<Position>,
	/// Lite-05/06: the broadcast and name whose datagram track takes the datagrams this
	/// subscription carries.
	pub(super) legacy: Option<LegacyTarget>,
}

/// Target for a single-group one-shot SUBSCRIBE fill (`SubFillRun`).
pub(super) struct FillTarget {
	pub(super) request: Option<track::GroupFill>,
	pub(super) info: track::Info,
	pub(super) framing: lite::Framing,
	pub(super) frame_end: Option<u64>,
}

impl TrackEntry {
	/// Lite-05/06: an idle copy goes live once its answer shows both where the feed starts
	/// and a group of it. START names the start but not the live edge, and a group can
	/// overtake it: on a descending track the first to land is the newest, which would read
	/// as a gap after the cache.
	pub(super) fn answered(&mut self, start: Option<u64>, first: Option<Position>) {
		self.start = self.start.or(start);
		self.first = self.first.or(first);
		if let (Some(start), Some(first), TrackTarget::Copy(copy)) = (self.start, self.first, &mut self.target) {
			copy.producer.set_live_from(first, Some(start));
		}
	}

	/// Remember that `group` is capped, forgetting every group whose stream can no longer end
	/// here: accounted for with no stream still open, since the publisher never opens a second.
	/// The rest are in flight. Only a publisher that never accounts for its groups leaves more
	/// than [`crate::ledger::MAX_RUNS`], which the tail holds no more of either.
	pub(super) fn mark_capped(&mut self, group: u64, counting: Option<u64>) {
		(self.capped.entry(group))
			// An earlier cap may have cut the group before anything counted on it.
			.and_modify(|held| *held = held.filter(|_| *held == counting))
			.or_insert(counting);
		let tail = self.tail.read();
		self.capped
			.retain(|&key, _| tail.carries(key) || !tail.covers(key..key.saturating_add(1)));
		if self.capped.len() > crate::ledger::MAX_RUNS {
			self.capped.pop_first();
		}
	}

	/// How its groups are framed, once its copy is accepted.
	pub(super) fn framing(&self) -> Option<lite::Framing> {
		match &self.target {
			TrackTarget::Copy(copy) => Some(copy.framing),
			_ => None,
		}
	}
}

/// A subscription's accepted copy of its track.
pub(super) struct Accepted {
	pub(super) producer: track::Producer,
	/// A separate recovery supplies history even where the feed overlaps it.
	/// Holds the budget it asked under, `Duration::MAX` for none.
	pub(super) recovery: Option<Duration>,
	/// How to read the track, from its TRACK_INFO.
	pub(super) framing: lite::Framing,
}

impl Accepted {
	/// Create the group a stream whose header is `hdr` carries.
	fn receive(&self, hdr: &lite::Group) -> Result<track::Received, Error> {
		let info = group::Info { start: hdr.key };
		match self.recovery {
			Some(budget) => self.producer.fill_group_at(info, hdr.frame_start, budget),
			None => self.producer.create_group_at(info, hdr.frame_start, 0..0),
		}
	}
}

/// The most streams that failed while parked a subscription remembers for its accept.
///
/// A live parked stream costs the peer stream credit, but a reset one returns it, so nothing
/// else bounds how many a peer opens and resets before its TRACK_INFO. Each names a group of
/// its own (see [`TrackEntry::refuse_duplicate`]), and the subscription's tail remembers no
/// more disjoint groups than this either. A publisher reaches it only by resetting thousands of
/// groups within the round trip its TRACK_INFO takes.
pub(super) const MAX_FAILED_PARKED: usize = crate::ledger::MAX_RUNS;

/// Group streams that beat their subscription's TRACK_INFO, each parked unread after its
/// header, which flow control bounds. The accept opens their groups at once, in the order
/// they arrived, so the copy receives them as it would have without the wait, and each
/// stream then takes its own. One that failed meanwhile keeps its place, so its group opens
/// and fails with the rest, as it would have without the wait, rather than go missing.
#[derive(Default)]
pub(super) struct Parked {
	/// The headers still waiting on the accept, in arrival order, which is ticket order.
	pub(super) waiting: Vec<Waiting>,
	/// How many of `waiting` failed, at most [`MAX_FAILED_PARKED`].
	failed: usize,
	/// Another failed past [`MAX_FAILED_PARKED`]. Its group would go missing, so the accept
	/// fails the whole subscription instead.
	flooded: bool,
	/// What the accept opened for each, until its stream takes it.
	pub(super) opened: HashMap<u64, Result<Open, Error>>,
	next: u64,
}

/// A group stream's header waiting on the accept.
pub(super) struct Waiting {
	ticket: u64,
	hdr: lite::Group,
	/// Opened on arrival, so the group start is accounted for even if the stream fails, and
	/// held until the accept, so the subscription does not end before the group does.
	reading: Reading,
	/// Why the stream already ended, for the accept to end its group with.
	failed: Option<Failure>,
}

/// Why a group stream ended before its group did.
pub(super) struct Failure {
	pub(super) err: Error,
	/// This side's transport evicted the stream, rather than the peer resetting it.
	pub(super) evicted: bool,
}

impl Failure {
	/// End the stream's `group`: given up if evicted, so a reader asks for it again.
	pub(super) fn end(self, group: crate::recv::Group) {
		match self.evicted {
			true => group.evict(),
			false => {
				let _ = group.abort(self.err);
			}
		}
	}
}

/// What a group stream's header opened in its subscription's copy.
pub(super) enum Open {
	Group(Opened),
	/// A one-shot SUBSCRIBE fill whose group is accepted in `GroupRecv` right before ingest,
	/// once SETUP has settled, so callers never observe a half-created group before its frames
	/// and Group State are read.
	Fill(Reading),
	/// Boxed: the rare arm, and the largest.
	Duplicate(Box<Duplicate>),
}

#[expect(clippy::large_enum_variant, reason = "transient return value matching Open")]
pub(super) enum ReadyOpen {
	Group(Opened),
	Fill(Reading),
}

/// The track copy or one-shot fill owning an opened group stream.
pub(super) enum OpenedTarget {
	Copy(Box<track::Producer>),
	Fill(track::FillReaders, i8),
}

/// A group stream's group, opened in its subscription's copy (or fill) for the stream to fill.
pub(super) struct Opened {
	pub(super) group: crate::recv::Group,
	pub(super) target: OpenedTarget,
	pub(super) framing: lite::Framing,
	pub(super) reading: Reading,
}

/// A group stream duplicating a copy still arriving, such as another subscription's stream
/// feeding the same copy. It waits unread, which its stream credit bounds, and is discarded
/// if that copy finishes or takes the group if it fails.
pub(super) struct Duplicate {
	/// The copy still arriving, whose readers wait while this holds it.
	pub(super) arriving: track::Hold,
	pub(super) track: track::Producer,
	/// Counted already, but parked while held: the copy it waits on arrives on another stream,
	/// which holds the end of whatever carries it, so a stall there never holds this one's.
	pub(super) reading: Reading,
}

impl Drop for TrackEntry {
	fn drop(&mut self) {
		// Groups the accept opened for streams that never took them end as cancelled with
		// the subscription, rather than dropped unfinished.
		let Some(parked) = &self.parked else {
			return;
		};
		// Parked streams share the state until they see it closed, so what waits lets go here.
		let (opened, _waiting) = match parked.write() {
			Ok(mut state) => (std::mem::take(&mut state.opened), std::mem::take(&mut state.waiting)),
			Err(_) => return,
		};
		for opened in opened.into_values().flatten() {
			if let Open::Group(opened) = opened {
				let _ = opened.group.abort(Error::Stream(crate::StreamError::Cancel));
			}
		}
	}
}

/// Counts one GROUP stream parked on its subscription for as long as it waits.
pub(super) struct ParkWait(Arc<atomic::AtomicUsize>);

impl ParkWait {
	pub(super) fn new(waits: &Arc<atomic::AtomicUsize>) -> Self {
		waits.fetch_add(1, atomic::Ordering::Relaxed);
		Self(waits.clone())
	}
}

impl Drop for ParkWait {
	fn drop(&mut self) {
		self.0.fetch_sub(1, atomic::Ordering::Relaxed);
	}
}

impl TrackEntry {
	pub(super) fn new(copy: Option<Accepted>, tail: kio::Producer<Tail>) -> Self {
		Self {
			target: match copy {
				Some(copy) => TrackTarget::Copy(copy),
				None => TrackTarget::Pending,
			},
			capped: Default::default(),
			parked: None,
			tail,
			start: None,
			first: None,
			legacy: None,
		}
	}

	/// Whether the entry already has a target (either a track copy or a single-group fill).
	pub(super) fn is_ready(&self) -> bool {
		!matches!(self.target, TrackTarget::Pending)
	}

	/// Give a single-group fill target to the subscription, unparking any waiting group streams.
	pub(super) fn accept_fill(&mut self, fill: FillTarget) {
		self.target = TrackTarget::Fill(fill);
		let (waiting, flooded) = self.take_waiting();
		if flooded && let Some(request) = self.take_fill_request() {
			request.reject(Error::TooManyRequests);
		}
		let mut opened = Vec::new();
		for waiting in waiting {
			match waiting.failed {
				None => opened.push((waiting.ticket, Ok(Open::Fill(waiting.reading)))),
				// No stream will take this one, so its group opens and fails here.
				Some(failure) => {
					if let Ok(opened) = self.open_fill(&waiting.hdr, waiting.reading) {
						failure.end(opened.group);
					}
				}
			}
		}
		self.resume_parked(opened);
	}

	/// Take the headers waiting on the accept, and whether more failed than it remembers.
	fn take_waiting(&mut self) -> (Vec<Waiting>, bool) {
		match self.parked.as_ref().map(kio::Producer::write) {
			Some(Ok(mut state)) => {
				state.failed = 0;
				(std::mem::take(&mut state.waiting), state.flooded)
			}
			_ => (Vec::new(), false),
		}
	}

	/// Hand each parked stream what the accept `opened` for it, by ticket.
	fn resume_parked(&mut self, opened: Vec<(u64, Result<Open, Error>)>) {
		if opened.is_empty() {
			// Every parked stream failed, so none is left to release this.
			self.parked = None;
		} else if let Some(parked) = &self.parked
			&& let Ok(mut state) = parked.write()
		{
			state.opened.extend(opened);
		}
	}

	/// Take the fill's request if no group stream has accepted it yet.
	pub(super) fn take_fill_request(&mut self) -> Option<track::GroupFill> {
		match &mut self.target {
			TrackTarget::Fill(fill) => fill.request.take(),
			_ => None,
		}
	}

	/// Whether a fill entry still holds its unaccepted request.
	pub(super) fn fill_pending(&self) -> bool {
		matches!(&self.target, TrackTarget::Fill(fill) if fill.request.is_some())
	}

	#[cfg(test)]
	pub(super) fn accepted(producer: track::Producer, framing: lite::Framing, tail: kio::Producer<Tail>) -> Self {
		Self::new(
			Some(Accepted {
				producer,
				framing,
				recovery: None,
			}),
			tail,
		)
	}

	/// Park a group stream whose `hdr` arrived before the copy, opening its [`Reading`] now so
	/// its key is accounted for in the tail even if reset or evicted before `TRACK_INFO` lands.
	pub(super) fn park(
		&mut self,
		hdr: &lite::Group,
		now: crate::clock::Instant,
	) -> (kio::Consumer<SendCell<Parked>>, u64) {
		let reading = Reading::open(&self.tail, Some(hdr.key), now);
		self.park_reading(hdr, reading)
	}

	/// [`Self::park`] for a group another subscription's stream carries.
	pub(super) fn park_lent(
		&mut self,
		hdr: &lite::Group,
		now: crate::clock::Instant,
	) -> (kio::Consumer<SendCell<Parked>>, u64) {
		let reading = Reading::lent(&self.tail, hdr.key, now);
		self.park_reading(hdr, reading)
	}

	fn park_reading(&mut self, hdr: &lite::Group, reading: Reading) -> (kio::Consumer<SendCell<Parked>>, u64) {
		let parked = self.parked.get_or_insert_with(Default::default);
		let ticket = match parked.write() {
			Ok(mut state) => {
				let ticket = state.next;
				state.next += 1;
				state.waiting.push(Waiting {
					ticket,
					hdr: hdr.clone(),
					reading,
					failed: None,
				});
				ticket
			}
			Err(_) => unreachable!("open while the entry holds it"),
		};
		(parked.consume(), ticket)
	}

	/// Refuse a stream whose group this subscription already carries, since the publisher opens
	/// one per group on a subscription. Another subscription's, such as a recovery's or another
	/// route's, may still take the group over (see [`Duplicate`]). So may one before lite-05,
	/// whose publisher may reset a group's stream and serve the group again, the reset landing last.
	pub(super) fn refuse_duplicate(&self, hdr: &lite::Group, version: Version) -> Result<(), Error> {
		if !version.has_track_stream() || !self.tail.read().carries(hdr.key) {
			return Ok(());
		}
		if let Ok(mut tail) = self.tail.write() {
			tail.refuse();
		}
		Err(Error::Duplicate)
	}

	/// Give the copy to the subscription, opening the groups of the streams parked on it.
	pub(super) fn accept(&mut self, copy: Accepted, version: Version, now: crate::clock::Instant) {
		let (waiting, flooded) = self.take_waiting();
		if flooded {
			tracing::warn!("too many groups reset before TRACK_INFO");
			let _ = copy.producer.clone().abort(Error::TooManyRequests);
		}
		self.target = TrackTarget::Copy(copy);
		let mut opened = Vec::new();
		for waiting in waiting {
			let open = self.open_with_reading(&waiting.hdr, waiting.reading, version, now);
			match (waiting.failed, open) {
				(None, open) => opened.push((waiting.ticket, open)),
				(Some(failure), Ok(Open::Group(opened))) => failure.end(opened.group),
				// Another copy holds the group, or the track refused it.
				(Some(_), _) => {}
			}
		}
		self.resume_parked(opened);
	}

	/// Take what the accept opened for the parked stream `ticket`.
	pub(super) fn unpark(&mut self, ticket: u64) -> Result<Open, Error> {
		let Some(parked) = &self.parked else {
			return Err(Error::Stream(crate::StreamError::Cancel));
		};
		let (opened, done) = match parked.write() {
			Ok(mut state) => {
				let opened = state
					.opened
					.remove(&ticket)
					.unwrap_or(Err(Error::Stream(crate::StreamError::Cancel)));
				(opened, state.opened.is_empty() && state.waiting.is_empty())
			}
			Err(_) => (Err(Error::Stream(crate::StreamError::Cancel)), false),
		};
		if done {
			self.parked = None;
		}
		opened
	}

	/// Withdraw the parked stream `ticket`, which failed before taking its group: the group ends
	/// with `failure` rather than waiting for a writer, now if the accept already opened it, else
	/// once it does.
	pub(super) fn withdraw(&mut self, ticket: u64, failure: Failure) {
		let Some(parked) = &self.parked else {
			return;
		};
		let (opened, done) = match parked.write() {
			Ok(mut state) => {
				let state = &mut *state;
				if let Ok(at) = state.waiting.binary_search_by_key(&ticket, |waiting| waiting.ticket) {
					if state.failed < MAX_FAILED_PARKED {
						state.failed += 1;
						state.waiting[at].failed = Some(failure);
					} else {
						state.flooded = true;
						state.waiting.remove(at);
					}
					return;
				}
				let opened = state.opened.remove(&ticket);
				(opened, state.opened.is_empty() && state.waiting.is_empty())
			}
			Err(_) => return,
		};
		if let Some(Ok(Open::Group(opened))) = opened {
			failure.end(opened.group);
		}
		if done {
			self.parked = None;
		}
	}

	/// Open the group of a stream whose header is `hdr` in the copy or fill.
	pub(super) fn open(
		&mut self,
		hdr: &lite::Group,
		version: Version,
		now: crate::clock::Instant,
	) -> Result<Open, Error> {
		let copy = match &self.target {
			TrackTarget::Fill(_) => return Ok(Open::Fill(Reading::open(&self.tail, Some(hdr.key), now))),
			TrackTarget::Copy(copy) => copy,
			TrackTarget::Pending => return Err(Error::Stream(crate::StreamError::Cancel)),
		};
		// Stats (groups/frames/bytes) are counted in the model as the group
		// is written, through the tagged `track::Producer`. The track counts
		// it as content once its first frame lands.
		let received = copy.receive(hdr);
		// The subscription's end waits until this stream is read. Counted
		// whatever the cache said, since the publisher counts every stream it
		// opens (a resubscribe resends a cached group), and only after the
		// cache holds the group, so a fetch held for the feed that sees it
		// accounted also finds it.
		let reading = Reading::open(&self.tail, Some(hdr.key), now);
		self.finish_open(hdr, version, received, reading, now)
	}

	/// Open `hdr`'s group in the copy for another subscription's stream carrying it.
	pub(super) fn open_lent(
		&mut self,
		hdr: &lite::Group,
		version: Version,
		now: crate::clock::Instant,
	) -> Result<Open, Error> {
		let reading = Reading::lent(&self.tail, hdr.key, now);
		self.open_with_reading(hdr, reading, version, now)
	}

	/// Open the group for a parked stream whose [`Reading`] was already opened on arrival.
	fn open_with_reading(
		&mut self,
		hdr: &lite::Group,
		reading: Reading,
		version: Version,
		now: crate::clock::Instant,
	) -> Result<Open, Error> {
		let copy = match &self.target {
			TrackTarget::Fill(_) => return Ok(Open::Fill(reading)),
			TrackTarget::Copy(copy) => copy,
			TrackTarget::Pending => return Err(Error::Stream(crate::StreamError::Cancel)),
		};
		let received = copy.receive(hdr);
		self.finish_open(hdr, version, received, reading, now)
	}

	pub(super) fn open_fill(&mut self, hdr: &lite::Group, reading: Reading) -> Result<Opened, Error> {
		let TrackTarget::Fill(fill) = &mut self.target else {
			return Err(Error::Stream(crate::StreamError::Cancel));
		};
		let Some(request) = fill.request.take() else {
			return Err(Error::Duplicate);
		};
		if hdr.key != request.key() {
			fill.request = Some(request);
			return Err(Error::Stream(crate::StreamError::Cancel));
		}
		let priority = request.priority();
		let readers = request.readers();
		let bounds = group::Bounds {
			start: hdr.frame_start,
			end: fill.frame_end,
		};
		match request.accept_from(fill.info.clone(), bounds) {
			Ok(Some(producer)) => Ok(Opened {
				group: crate::recv::Group::new(producer),
				target: OpenedTarget::Fill(readers, priority),
				framing: fill.framing,
				reading,
			}),
			Ok(None) => Err(Error::Duplicate),
			Err(err) => Err(err),
		}
	}

	fn finish_open(
		&mut self,
		hdr: &lite::Group,
		version: Version,
		received: Result<track::Received, Error>,
		reading: Reading,
		now: crate::clock::Instant,
	) -> Result<Open, Error> {
		let TrackTarget::Copy(Accepted { producer, .. }) = &mut self.target else {
			return Err(Error::Stream(crate::StreamError::Cancel));
		};
		// A route's first group says where its live feed is, when its answer does
		// not: even one the cache already holds, as an idle copy asked from its
		// head gets back. The copy goes live once the cache shows that group.
		// Lite-07's answer does, and a group can overtake it: on a descending
		// track the first to land is the newest, not where the feed starts.
		if !producer.is_live() {
			let first = Position {
				group: hdr.key,
				frame: hdr.frame_start,
			};
			if !version.has_track_stream() {
				producer.set_live_from(first, None);
			} else if !version.has_largest() {
				self.first = self.first.or(Some(first));
				if let (Some(start), Some(first)) = (self.start, self.first) {
					producer.set_live_from(first, Some(start));
				}
			}
		}
		self.place(hdr, version, received, reading, now)
	}

	/// Open the group of a held stream again, once the copy it waited on failed.
	pub(super) fn reopen(
		&self,
		hdr: &lite::Group,
		version: Version,
		reading: Reading,
		now: crate::clock::Instant,
	) -> Result<Open, Error> {
		let TrackTarget::Copy(copy) = &self.target else {
			return Err(Error::Stream(crate::StreamError::Cancel));
		};
		let received = copy.receive(hdr);
		self.place(hdr, version, received, reading, now)
	}

	/// Give a stream what the cache answered for its header.
	fn place(
		&self,
		hdr: &lite::Group,
		version: Version,
		received: Result<track::Received, Error>,
		mut reading: Reading,
		now: crate::clock::Instant,
	) -> Result<Open, Error> {
		let TrackTarget::Copy(Accepted {
			producer,
			framing,
			recovery,
		}) = &self.target
		else {
			return Err(Error::Stream(crate::StreamError::Cancel));
		};
		let mut group = match received {
			Ok(track::Received::Group(group)) => group,
			Ok(track::Received::Held(arriving)) => {
				return Ok(Open::Duplicate(Box::new(Duplicate {
					arriving,
					track: producer.clone(),
					reading,
				})));
			}
			// The group is at or past the end the publisher declared, which no
			// later stream can repair. Before lite-05 only a local finish sets
			// an end, and lite-05 specified an inclusive one, so its last
			// group lands on it: drop only that stream there.
			Err(Error::Closed)
				if !matches!(
					version,
					Version::Lite01 | Version::Lite02 | Version::Lite03 | Version::Lite04 | Version::Lite05
				) =>
			{
				tracing::warn!(group = hdr.key, "group past the declared end of track");
				let _ = producer.clone().abort(Error::ProtocolViolation);
				return Err(Error::ProtocolViolation);
			}
			// A whole copy the cache already holds refuses this one. Its span, as any copy that
			// finished it says, holds no other start, which this subscription accounts for as the
			// copy's own stream did for its subscription, as with a duplicate of a copy still
			// arriving once it settles.
			Err(err) => {
				let end = producer.consume().span_end(hdr.key.saturating_add(1));
				reading.account(hdr.key..end, now);
				return Err(err);
			}
		};
		if recovery.is_some() {
			group.historical();
		}
		if version.has_track_stream() {
			reading.writing(&group.handle());
		}
		Ok(Open::Group(Opened {
			group: crate::recv::Group::new(group),
			target: OpenedTarget::Copy(Box::new(producer.clone())),
			framing: *framing,
			reading,
		}))
	}
}

impl Subscriber {
	/// Hears on one more stream what the peer says of the relays a copy comes through, over a link.
	pub(super) fn hear(&self, told: &Told) -> Option<super::super::Hear> {
		let link = self.link.as_ref()?;
		Some(super::super::Hear::new(link, self.peer_setup.clone(), told))
	}

	pub(super) fn legacy_target(&self, name: &str) -> LegacyTarget {
		LegacyTarget {
			tracks: self.legacy_datagrams.clone(),
			name: name.to_owned(),
		}
	}

	pub fn new(config: SubscriberConfig) -> Self {
		// Identity for incoming-hop loop detection. Derived from the local
		// origin we publish into so it matches the relay identity across
		// every session sharing that origin, required for cross-session
		// loop detection.
		let self_origin = crate::Hop::from(config.origin.node());
		let draining = crate::goaway::Draining::new(config.going_away, config.session.liveness());
		// TEMPORARY MIGRATION (lite-06 -> lite-07), delete once no pre-lite-07 relay joins
		// a mesh: a pre-lite-07 link is priced at its declared or default cost rather than
		// by RTT, so a route detouring through a pre-lite-07 relay undercuts RTT-priced
		// lite-07 paths and pulls traffic through it. Ranking each link marked peer or
		// upstream one step lower (non-positive priorities shift down, positive ones count
		// as 0) puts any pure lite-07 path at the default rank first, since priority decides
		// before cost and a path keeps its lowest link's, while a broadcast reachable only
		// through that relay still bridges and the configured order among such links stays
		// (only positives, and -127 with -128, collapse).
		// A client publishing directly (`Link::Local`) keeps its rank.
		let origin = match !config.version.has_routes() && config.origin.link() != origin::Link::Local {
			true => {
				let priority = config.origin.priority().value().min(0).saturating_sub(1);
				config.origin.with_priority(origin::Priority::new(priority))
			}
			false => config.origin,
		};
		let shared = Arc::new(Shared {
			link: config.link,
			session: config.session,
			runtime: config.runtime,
			origin,
			recv_bandwidth: config.recv_bandwidth,
			self_origin,
			peer_node: config.peer_node,
			subscribes: Default::default(),
			handovers: Default::default(),
			pumps: kio::Queue::new(),
			budget: Default::default(),
			datagrams: Default::default(),
			datagram_ends: Default::default(),
			datagrams_unrouted: Default::default(),
			ended: Default::default(),
			next_id: Default::default(),
			version: config.version,
			peer_setup: config.peer_setup,
			setup_waits: Default::default(),
			park_waits: Default::default(),
			cost: config.cost,
			sources: kio::Queue::new(),
			direct: kio::Queue::new(),
			announce_streams: kio::Queue::new(),
			draining,
			auth: config.auth,
			announces: config.announces,
			announce_bytes: config.announce_bytes,
			tracks: config.tracks,
			viewers: config.viewers,
			minted: Default::default(),
		});
		Self {
			shared,
			legacy_datagrams: Default::default(),
		}
	}

	/// Record the error that ended the session. The first one wins: a later cancel
	/// from dropping the driver must not replace it.
	pub(super) fn note_end(&self, err: &Error) {
		let mut slot = self.ended.lock();
		if slot.is_none() {
			*slot = Some(err.clone());
		}
	}

	/// The recorded session end, or stream cancellation for a run dropped mid-session.
	pub(super) fn end_reason(&self) -> Error {
		self.ended
			.lock()
			.clone()
			.unwrap_or(Error::Stream(crate::StreamError::Cancel))
	}

	/// What pulling content across this session's link costs, added to the route cost
	/// of every announcement received over it.
	///
	/// A locally configured price wins, since what we charge our own routing is local
	/// policy. Otherwise we charge what the peer declared, which is how a server that
	/// cannot tell a sibling from a stranger prices a link: the dialer that chose the
	/// peer declares the price for both of them. Falls back to
	/// [`super::super::DEFAULT_COST`] when neither priced it, and to `0` on a version that
	/// carries no cost at all, whose routes rank on hop count alone.
	///
	/// Our own price short-circuits the peer's, so a session that configured one never
	/// blocks on a SETUP to start routing.
	pub(super) fn poll_link_cost(&self, waiter: &kio::Waiter) -> Poll<u64> {
		// Older versions carry no cost on the wire, so nothing is charged and their
		// routes rank on hop count alone. Returning early also avoids blocking on a
		// SETUP that versions without a Setup Stream never send.
		if !self.version.has_route_cost() {
			return Poll::Ready(0);
		}
		match self.cost {
			Some(cost) => Poll::Ready(cost),
			None => self
				.peer_setup
				.poll_cost(waiter)
				.map(|cost| cost.unwrap_or(super::super::DEFAULT_COST)),
		}
	}

	/// Apply one received announce message to the origin and the per-stream
	/// bookkeeping in `run` and `announced`.
	pub(super) fn handle_announce(
		&mut self,
		prefix: &Path,
		announce: lite::AnnounceBroadcast,
		run: &mut PrefixRun,
		announced: &mut Announced,
	) -> Result<(), Error> {
		match announce {
			lite::AnnounceBroadcast::Active { suffix, hops, cost } => {
				let suffix = match self.version.has_announce_id() {
					// Every `active` assigns the next ordinal, even ones we drop locally.
					// Only lite-07 refuses a forwarded path, and it never reaches here.
					true => run.decoder.start(Some(suffix))?.ok_or(Error::ProtocolViolation)?,
					// Nothing references an announcement here, so there are no bases.
					false => suffix.rest,
				};
				let path = prefix.join(&suffix)?;
				if lite::update_supported(self.version) && !self.version.has_announce_id() && announced.contains(&path)
				{
					// lite-05 only: a duplicate ANNOUNCE for an already-announced path is an update;
					// atomically replace its metadata. Lite06+ updates by announce id, and older
					// versions never defined updates, so both fall through to start_announce, which
					// rejects the duplicate (Error::ProtocolViolation).
					self.update_announce(path, hops, cost, run.link_cost, run.responder_origin, announced)?;
				} else {
					// An announcement here names no identity, so the session mints one.
					self.start_announce(path, None, hops, cost, run.link_cost, run.responder_origin, announced)?;
				}
			}
			lite::AnnounceBroadcast::Ended { suffix, .. } => {
				let path = prefix.join(&suffix)?;
				tracing::debug!(broadcast = %self.log_path(&path), "unannounced");
				announced.withdraw(&path);
			}
			lite::AnnounceBroadcast::EndedId { id } => {
				// Resolve and retire the id; an unknown or already-retired id is a
				// protocol violation.
				let path = prefix.join(&run.decoder.end(id)?.ok_or(Error::ProtocolViolation)?)?;
				tracing::debug!(broadcast = %self.log_path(&path), "unannounced");
				announced.withdraw(&path);
			}
			lite::AnnounceBroadcast::Update { id, hops, cost, .. } => {
				// Resolve the id; it stays live (the replacement reuses it). An unknown
				// or retired id is a protocol violation.
				let suffix = run.decoder.get(id)?;
				let path = prefix.join(&suffix)?;
				self.update_announce(path, hops, cost, run.link_cost, run.responder_origin, announced)?;
			}
			lite::AnnounceBroadcast::Skipped => {}
			// Only lite-07 carries the route layer, on a stream of its own.
			lite::AnnounceBroadcast::Start { .. }
			| lite::AnnounceBroadcast::Change { .. }
			| lite::AnnounceBroadcast::End { .. }
			| lite::AnnounceBroadcast::Synced { .. }
			| lite::AnnounceBroadcast::Request { .. }
			| lite::AnnounceBroadcast::Ok
			| lite::AnnounceBroadcast::Route { .. }
			| lite::AnnounceBroadcast::RouteEnd { .. }
			| lite::AnnounceBroadcast::Dead { .. }
			| lite::AnnounceBroadcast::Drain { .. }
			| lite::AnnounceBroadcast::Floor { .. } => return Err(Error::ProtocolViolation),
		}
		Ok(())
	}

	/// Records the advertisement either way. Returns `Ok(true)` if it was accepted
	/// and attached a route, or `Ok(false)` if it was declined locally.
	#[expect(
		clippy::too_many_arguments,
		reason = "private plumbing; a single-use argument struct would only rename the parameters"
	)]
	pub(super) fn start_announce(
		&mut self,
		path: Path,
		// The identity and epoch the peer announced, fixed until it restarts or retracts.
		identity: Option<(crate::Identity, u64)>,
		hops: crate::Hops,
		// The route cost off the wire, i.e. as the peer advertised it.
		// [`Cost::UNKNOWN`] before lite-06, leaving the hop chain as the only
		// routing input as before.
		cost: crate::origin::Cost,
		// This link's price, added to the wire cost.
		link_cost: u64,
		// Lite05+: the announce sender's origin id (from AnnounceOk). The sender no
		// longer stamps itself onto the chain, so we append it here to reconstruct
		// the full `[src...sender]` chain Lite04 stored. None for older versions,
		// where the sender already appended itself.
		responder_origin: Option<crate::Hop>,
		announced: &mut Announced,
	) -> Result<bool, Error> {
		// One current advertisement per prefix per stream. Test what the peer
		// advertised, not only what we accepted locally.
		if announced.contains(&path) {
			return Err(Error::ProtocolViolation);
		}

		// The peer holds this prefix now. Everything below either accepts the announcement,
		// replacing this, or declines it and leaves it exactly as reserved. Past the
		// session's cap this refuses the announce stream instead.
		announced.reserve(path.clone(), identity)?;

		let Some(hops) = self.chain(&path, hops, responder_origin) else {
			return Ok(false);
		};

		tracing::debug!(route = %self.log_path(&path), hops = hops.len(), "announce");

		// Announce this session's route into the origin: paths under the prefix
		// resolve through this session on demand. An error means the prefix is
		// outside our scope, so don't serve it. Reflections are already
		// filtered above.
		let route = self.announced_route(&path, hops, cost, link_cost, responder_origin, announced);
		announced.offer(self, path, route)
	}

	/// The route to announce for a prefix this peer advertised, charging our
	/// link's price on top of the cost it advertised.
	///
	/// Once the peer has sent a GOAWAY, or while it is stale, every route it announces
	/// starts out draining, including a restart of one already attached: a connection on
	/// its way out, or one that stopped answering, must not win selection, however good the
	/// path it advertises looks.
	///
	/// The identity and epoch are the ones the peer announced at `path`: an update
	/// carries neither, since it never changes the stream.
	fn announced_route(
		&self,
		path: &Path,
		hops: crate::Hops,
		cost: crate::origin::Cost,
		link_cost: u64,
		responder: Option<crate::Hop>,
		announced: &Announced,
	) -> crate::origin::RouteInfo {
		let mut route = match announced.identity(path) {
			Some((identity, epoch)) => crate::origin::RouteInfo::new().with_identity(identity, epoch),
			None => crate::origin::RouteInfo::new(),
		}
		.with_hops(hops)
		.with_cost(cost.charged(link_cost))
		.with_via(self.via(responder))
		.with_peer_node(self.peer_node);

		route.draining = announced.draining;
		route
	}

	/// The announcing session's declared or assigned identity, for split-horizon.
	///
	/// A non-zero AnnounceOk origin is the declared id. Otherwise the caller-assigned
	/// identity stands in, locally: it is never written into the hop chain.
	pub(super) fn via(&self, responder: Option<crate::Hop>) -> crate::Hop {
		responder
			.filter(|hop| *hop != crate::Hop::UNKNOWN)
			.unwrap_or(self.peer_node.into())
	}

	/// Handle an ANNOUNCE_UPDATE (an explicit update status, or a duplicate ANNOUNCE on
	/// lite-05).
	///
	/// An update carries no content claim, so this session's route re-prices in
	/// place whatever the new chain says: in-flight tracks keep flowing and the
	/// origin only hands over if the winner changed.
	/// The advertisement is already live, so this can attach a route even when the
	/// original advertisement was declined locally.
	///
	/// Returns `Ok(false)` if the new hop chain is a reflected loop (this session's
	/// route is now gone), `Ok(true)` otherwise.
	pub(super) fn update_announce(
		&mut self,
		path: Path,
		hops: crate::Hops,
		// The route cost off the wire and this link's price. See `start_announce`.
		cost: crate::origin::Cost,
		link_cost: u64,
		// Lite05+: the announce sender's origin id (from AnnounceOk), appended here to
		// rebuild the full chain since the sender no longer stamps itself. None for older
		// versions. See `start_announce`.
		responder_origin: Option<crate::Hop>,
		announced: &mut Announced,
	) -> Result<bool, Error> {
		// Reflected loop (or a full chain): detach its route but keep the advertisement live.
		let Some(hops) = self.chain(&path, hops, responder_origin) else {
			announced.declined(path);
			return Ok(false);
		};

		tracing::debug!(route = %self.log_path(&path), hops = hops.len(), "update");
		let metadata = self.announced_route(&path, hops, cost, link_cost, responder_origin, announced);

		// A re-price keeps the route's prefix (and its
		// served paths) and re-prices in place. In-flight tracks keep flowing.
		if let Some(entry) = announced.attached(&path) {
			entry.update(metadata);
			return Ok(true);
		}

		announced.offer(self, path, metadata)
	}

	/// Whether `hops` passed through this node: the claim came back, and filed again it
	/// would keep itself alive once its source left.
	pub(super) fn names_self(&self, hops: &crate::Hops) -> bool {
		hops.contains(&self.self_origin)
	}

	/// The full chain of a new or replacing advertisement, or `None` when it is
	/// reflected or exceeds the origin's hop limit.
	fn chain(&self, path: &Path, mut hops: crate::Hops, responder_origin: Option<crate::Hop>) -> Option<crate::Hops> {
		let reflected = match responder_origin {
			// A chain already naming the sender came back through it. Zero names
			// nobody and may repeat; every identified sender must be appended once.
			Some(responder) => {
				(responder != crate::Hop::UNKNOWN && hops.contains(&responder))
					|| hops.push(responder).is_err()
					|| self.names_self(&hops)
			}
			None => self.names_self(&hops),
		};
		if reflected {
			tracing::debug!(route = %self.log_path(path), "dropping reflected announce");
			return None;
		}

		// Lite03 carries anonymous placeholders, and Lite01/02 carry no path.
		// Keep an anonymous mark so downstream ranks unidentified paths last.
		if hops.is_empty() {
			hops.push(crate::Hop::UNKNOWN)
				.expect("an empty hop chain always has room for one entry, and repeats nothing");
		}
		if !matches!(self.version, Version::Lite01 | Version::Lite02) && hops.len() > self.origin.max_hops().get() {
			tracing::debug!(route = %self.log_path(path), hops = hops.len(), "dropping announce beyond hop limit");
			return None;
		}
		Some(hops)
	}

	/// Remove a subscription, releasing the session's handle on its producer.
	pub(super) fn remove_subscribe(&self, id: u64) {
		self.handovers.leave(id);
		self.subscribes.lock().remove(&id);
	}

	/// Remove a subscription its publisher finished. On lite-05/06 it keeps routing its
	/// datagrams to its name's datagram track, which may register meanwhile, until the ends
	/// apply, which the returned consumer's close reports.
	pub(super) fn finish_subscribe(&self, id: u64) -> Option<kio::Consumer<()>> {
		self.handovers.leave(id);
		let removed = self.subscribes.lock().remove(&id);
		let legacy = removed.and_then(|mut entry| entry.legacy.take())?;
		let mut ends = self.datagram_ends.lock();
		ends.subscribes.push((id, legacy));
		Some(ends.applied.consume())
	}

	/// Apply the datagram ends the sources read, once the driver routed the datagrams received
	/// with them: it read the transport's queue empty. A publisher sends a track's last datagram
	/// right before its end, and a fresh track's answer, first datagram and end can all share a
	/// receive pass. A peer keeping the queue full delays its tracks' ends, holding nothing more.
	pub(super) fn end_datagrams(&self) {
		let ends = {
			let mut ends = self.datagram_ends.lock();
			// Nothing queued: keep `applied`, whose drop would publish a close nobody awaits.
			if ends.tracks.is_empty() && ends.shared.is_empty() && ends.subscribes.is_empty() {
				return;
			}
			std::mem::take(&mut *ends)
		};
		for (id, producer) in ends.tracks {
			self.datagrams.lock().remove(&id);
			producer.finish();
		}
		for (key, producer) in ends.shared {
			key.remove(&producer);
			producer.finish();
		}
	}

	/// Decode one datagram body and hand it to the datagram track it was sent for, or return
	/// the Subscribe ID it names when that subscription has no datagram track: one unknown,
	/// ended, or not yet answered.
	///
	/// A datagram track's subscription takes its datagrams. On lite-05/06 a stream track's
	/// subscription carries its name's datagrams too, which go to that name's datagram track.
	/// A body past the wire cap names no subscription.
	pub(super) fn route_datagram(&self, payload: bytes::Bytes) -> Result<Option<u64>, Error> {
		if payload.len() > lite::Datagram::MAX_SIZE {
			return Ok(None);
		}
		let dg = lite::Datagram::decode(payload, self.version)?;
		let Some((mut producer, timescale)) = self.datagram_target(dg.subscribe) else {
			return Ok(Some(dg.subscribe));
		};
		// A scale-less datagram's timestamp is bare, which the track checks is its key.
		// Lite-05/06 stamp every datagram, but their copy drops it as it does a frame's, so the
		// sequence stands in as the key.
		let timestamp = match timescale {
			Some(scale) => {
				Timestamp::new(dg.timestamp, scale).map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?
			}
			None => Timestamp::unscaled(dg.sequence.unwrap_or(dg.timestamp)),
		};
		let datagram = crate::datagram::Datagram::new(timestamp, dg.payload);
		// Lite-05/06 name a sequence, which a hop to a peer of those versions sends again.
		match dg.sequence {
			Some(sequence) => producer.write_wire(datagram, sequence)?,
			None => producer.write(datagram)?,
		}
		Ok(None)
	}

	/// The datagram track Subscribe ID `id` delivers to, and its datagrams' timescale.
	fn datagram_target(&self, id: u64) -> Option<(datagram::Producer, Option<Timescale>)> {
		if let Some(entry) = self.datagrams.lock().get(&id) {
			return Some((entry.producer.clone(), entry.timescale));
		}
		let key = match self.subscribes.lock().get(&id) {
			Some(entry) => entry.legacy.clone()?,
			None => {
				let ends = self.datagram_ends.lock();
				ends.subscribes.iter().find(|(ended, _)| *ended == id)?.1.clone()
			}
		};
		let legacy = key.tracks.lock();
		let entry = legacy.get(&key.name)?;
		Some((entry.producer.clone(), entry.timescale))
	}

	pub(super) fn log_path<'a>(&'a self, path: &'a Path) -> crate::path::Rooted<'a> {
		crate::path::Rooted(self.origin.root(), path)
	}
}

/// The subscriber half's driver: the announce prefixes, the uni-stream accept
/// loop, PROBE feedback, datagrams, and the per-source serve machines. Only an
/// error ends it.
// Owns the active subscriptions for exactly as long as the driver. A dropped
// driver is how a cancelled session unwinds, so cleanup cannot depend on any
// poll returning Ready.
pub(super) struct SubscriptionCleanup(
	pub(super) Lock<HashMap<u64, TrackEntry>>,
	pub(super) Lock<HashMap<u64, DatagramEntry>>,
);

impl SubscriptionCleanup {
	/// End every active subscription with the session's error. Group machines own
	/// their cleanup independently; this records the track's terminal state.
	///
	/// Even a subscription the publisher already ended aborts: finishing it before its tail
	/// settled would report what arrived as the whole track. Once the declared end settled,
	/// [`track::Producer::abort`] ends its readers cleanly instead. Before lite-05 the FIN
	/// is that end, declared here at the live edge since nothing more can arrive.
	pub(super) fn abort(&self, err: &Error) {
		for (_, entry) in self.1.lock().drain() {
			entry.producer.abort(err.clone());
		}
		for (_, mut entry) in self.0.lock().drain() {
			// A track still waiting on TRACK_INFO has no copy yet: its request rejects with
			// the session's end instead.
			let TrackTarget::Copy(Accepted { producer, .. }) =
				std::mem::replace(&mut entry.target, TrackTarget::Pending)
			else {
				continue;
			};
			if entry.tail.read().is_ended() {
				let _ = producer.finish_shared();
			}
			let _ = producer.abort(err.clone());
		}
	}
}

impl Drop for SubscriptionCleanup {
	fn drop(&mut self) {
		// A session that ended with an error already aborted these with it; what
		// remains was cancelled with the driver, which ends the session: a route replacing
		// it continues what these copies closed short.
		self.abort(&crate::SessionError::Cancel.into());
	}
}
