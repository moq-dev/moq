#![expect(
	clippy::large_enum_variant,
	reason = "stream state machines keep working state inline and variant sizes vary by build"
)]

use crate::driver::Transport;
use crate::transport::poll::Session as _;
use crate::{datagram, frame, group, origin, track};
use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	sync::{Arc, atomic},
	task::{Poll, ready},
	time::Duration,
};

use crate::{
	Error, Path, Timescale, Timestamp, bandwidth,
	coding::{Decode as _, Encode as _, Reader, Recv, Stream},
	lite,
	track::{Position, Subscription},
	util::SendCell,
};

use super::{Version, error::protocol_violation, publisher::NoUpdate};
use crate::tail::{self, Reading, Settle, Tail};

use kio::Lock;

mod fills;
use fills::{FillAsk, RangeFills, Recovery, Refusal};
mod fit;
pub(super) mod route_stream;
mod routed;
#[cfg(feature = "_fuzz")]
pub use routed::{ClaimBench, ClaimShape};

pub(super) struct SubscriberConfig {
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
	pub peer_setup: super::PeerSetup,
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

/// A session's subscriber half, a handle every machine and track holds its own clone of.
///
/// The session state is shared by every source. Only the legacy datagram map is source-specific.
#[derive(Clone)]
pub(super) struct Subscriber {
	shared: Arc<Shared>,
	/// Lite-05/06 carry both kinds on one SUBSCRIBE. Direct and announced
	/// sources can coexist at the same path, so each source owns its own map.
	legacy_datagrams: Lock<HashMap<String, DatagramEntry>>,
}

#[derive(Clone)]
struct LegacyTarget {
	tracks: Lock<HashMap<String, DatagramEntry>>,
	name: String,
}

impl LegacyTarget {
	fn remove(&self, producer: &datagram::Producer) {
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

pub(super) struct Shared {
	runtime: crate::clock::Deadlines,
	session: Transport,

	origin: origin::Producer,
	recv_bandwidth: Option<bandwidth::Producer>,
	// Session-level origin id shared with the Publisher. Used to drop reflected
	// announces: any incoming announce whose hop chain already passed through us
	// has looped, so it is neither used as a route nor forwarded. On lite-04/05
	// we also ask the peer to filter them out (AnnounceRequest.exclude_hop) so
	// they never hit the wire, but this check is what makes it correct.
	self_origin: crate::Hop,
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
	peer_node: crate::NodeId,
	subscribes: Lock<HashMap<u64, TrackEntry>>,
	/// The datagram tracks subscribed upstream, by Subscribe ID, once their datagrams can be
	/// read.
	datagrams: Lock<HashMap<u64, DatagramEntry>>,
	/// The datagram tracks ended, and on lite-05/06 the subscriptions carrying them, while the
	/// driver routes the datagrams received with their end; see [`Self::end_datagrams`].
	datagram_ends: Lock<DatagramEnds>,
	/// Datagrams received for a subscription with no datagram track, which
	/// [`crate::session::Stats::datagrams_unrouted`] reports.
	pub(super) datagrams_unrouted: Arc<atomic::AtomicU64>,
	/// Why this session ended, once it has. A track still waiting on TRACK_INFO has no
	/// copy in [`Self::subscribes`], so dropping its request reads this instead of
	/// becoming [`Error::Dropped`].
	ended: Lock<Option<Error>>,
	next_id: Arc<atomic::AtomicU64>,
	version: Version,
	/// The peer's advertised SETUP (lite-05+), set when its Setup stream is read.
	peer_setup: super::PeerSetup,
	/// GROUP streams parked until the peer's SETUP says how to read their header.
	setup_waits: Arc<atomic::AtomicUsize>,
	/// GROUP streams parked until their subscription's TRACK_INFO says how to read them.
	park_waits: Arc<atomic::AtomicUsize>,
	/// Local policy overriding the peer's declared egress price. See `poll_link_cost`.
	cost: Option<u64>,
	/// Sources minted by the announce half, drained by the driver into
	/// [`SourceServe`] machines.
	sources: kio::Queue<MintedSource>,
	/// Direct unannounced broadcasts requested through [`crate::Session::consume_broadcast`].
	pub(super) direct: kio::Queue<crate::session::DirectRequest>,
	/// Lite-07: the Announce Streams the peer opened, for the route layer to read. It
	/// allows the peer one. Boxed, since the queue keeps room for several once it held one.
	announce_streams: kio::Queue<Box<route_stream::Reader>>,
	/// Whether this session's routes rank as draining: either side sent a GOAWAY, or the peer is stale.
	draining: crate::goaway::Draining,
	auth: crate::auth::Link,
	/// Broadcasts the peer may have announced at once (`session::Limits::announces`).
	pub(super) announces: crate::session::Slots,
	/// Bytes of path the peer's lite-07 claims may name at once.
	announce_bytes: crate::session::Slots,
	/// Tracks the peer's TRACKS listings may hold at once (`session::Limits::tracks`).
	tracks: crate::session::Slots,
	/// The viewers whose sum the PROBE stream sends as its target.
	pub(super) viewers: bandwidth::Viewers,
	/// The identities minted for the paths the peer advertises without one, shared by the
	/// announce streams.
	minted: Minted,
}

/// The identity a session minted for each path a peer advertises without one (every
/// version before lite-07), shared by its announce streams: a peer serves one broadcast at
/// a path at a time, so the path advertised on two streams at once is one stream. The peer
/// ending it on any stream retires its identity, so the next advertisement is a new stream
/// with a fresh one, even while a lagging stream still holds the old: holders alone cannot
/// tell a replacement from continuity. A stream closing only lets go of it.
#[derive(Clone, Default)]
struct Minted(Lock<HashMap<Path, (crate::Identity, usize)>>);

impl Minted {
	fn acquire(&self, path: &Path) -> crate::Identity {
		let mut minted = self.0.lock();
		let (identity, holders) = minted
			.entry(path.clone())
			.or_insert_with(|| (crate::identity::minted(), 0));
		*holders += 1;
		identity.clone()
	}

	/// Let go of `identity`, retiring it if the peer `ended` its advertisement. A no-op once
	/// another stream's end retired it.
	fn release(&self, path: &Path, identity: &crate::Identity, ended: bool) {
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
struct DatagramEntry {
	producer: datagram::Producer,
	/// The units of every datagram Timestamp on the wire, or `None` when they carry none.
	timescale: Option<Timescale>,
}

/// What the sources ended, applied once the driver read the datagrams queued with it.
#[derive(Default)]
struct DatagramEnds {
	/// Lite-07: the datagram tracks the publisher finished, by Subscribe ID.
	tracks: Vec<(u64, datagram::Producer)>,
	/// Lite-05/06: the datagram tracks whose stream track finished, by broadcast and name.
	shared: Vec<(LegacyTarget, datagram::Producer)>,
	/// Lite-05/06: the subscriptions finished, by Subscribe ID, with the broadcast and name
	/// whose datagram track takes their datagrams.
	subscribes: Vec<(u64, LegacyTarget)>,
	/// Closed once these ends apply. Each serve that queued one keeps its stream until then, so
	/// the peer's stream credit bounds what a datagram flood can leave queued.
	applied: kio::Producer<()>,
}

/// Where an active subscription routes incoming GROUP streams.
enum TrackTarget {
	/// Registered before `TRACK_INFO` lands; incoming groups park until ready.
	Pending,
	/// A track copy fed by a normal or recovery `SUBSCRIBE`.
	Copy(Accepted),
	/// Lite-07: a single-group bounded fill served via one-shot `SUBSCRIBE`.
	Fill(FillTarget),
}

struct TrackEntry {
	/// Where the subscription's groups go, once ready.
	target: TrackTarget,
	/// Lite-07: group keys that were ever capped mid-group by a `Position` End on this
	/// subscription, so a bare FIN without `GROUP_END` marks them back-cut.
	capped: std::collections::HashSet<u64>,
	/// The group streams that arrived before the copy, while any wait. Parked groups hold
	/// group writers, which reach the whole track model: the cell proves `Send` once here, so
	/// the session driver's proof stays within the default recursion limit.
	parked: Option<kio::Producer<SendCell<Parked>>>,
	/// The groups received so far, so the subscription's end can wait for the ones owed.
	tail: kio::Producer<Tail>,
	/// Lite-05/06: where the feed starts, from SUBSCRIBE_START.
	start: Option<u64>,
	/// Lite-05/06: the first group header, which says where the live feed is.
	first: Option<Position>,
	/// Lite-05/06: the broadcast and name whose datagram track takes the datagrams this
	/// subscription carries.
	legacy: Option<LegacyTarget>,
}

/// Target for a single-group one-shot SUBSCRIBE fill (`SubFillRun`).
struct FillTarget {
	request: Option<track::GroupFill>,
	info: track::Info,
	framing: lite::Framing,
	frame_end: Option<u64>,
}

impl TrackEntry {
	/// Lite-05/06: an idle copy goes live once its answer shows both where the feed starts
	/// and a group of it. START names the start but not the live edge, and a group can
	/// overtake it: on a descending track the first to land is the newest, which would read
	/// as a gap after the cache.
	fn answered(&mut self, start: Option<u64>, first: Option<Position>) {
		self.start = self.start.or(start);
		self.first = self.first.or(first);
		if let (Some(start), Some(first), TrackTarget::Copy(copy)) = (self.start, self.first, &mut self.target) {
			copy.producer.set_live_from(first, Some(start));
		}
	}

	fn mark_capped(&mut self, group: u64) {
		self.capped.insert(group);
	}

	fn is_capped(&self, group: u64) -> bool {
		self.capped.contains(&group)
	}
}

/// A subscription's accepted copy of its track.
struct Accepted {
	producer: track::Producer,
	/// A separate recovery supplies history even where the feed overlaps it.
	/// Holds the budget it asked under, `Duration::MAX` for none.
	recovery: Option<Duration>,
	/// How to read the track, from its TRACK_INFO.
	framing: lite::Framing,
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
const MAX_FAILED_PARKED: usize = crate::ledger::MAX_RUNS;

/// Group streams that beat their subscription's TRACK_INFO, each parked unread after its
/// header, which flow control bounds. The accept opens their groups at once, in the order
/// they arrived, so the copy receives them as it would have without the wait, and each
/// stream then takes its own. One that failed meanwhile keeps its place, so its group opens
/// and fails with the rest, as it would have without the wait, rather than go missing.
#[derive(Default)]
struct Parked {
	/// The headers still waiting on the accept, in arrival order, which is ticket order.
	waiting: Vec<Waiting>,
	/// How many of `waiting` failed, at most [`MAX_FAILED_PARKED`].
	failed: usize,
	/// Another failed past [`MAX_FAILED_PARKED`]. Its group would go missing, so the accept
	/// fails the whole subscription instead.
	flooded: bool,
	/// What the accept opened for each, until its stream takes it.
	opened: HashMap<u64, Result<Open, Error>>,
	next: u64,
}

/// A group stream's header waiting on the accept.
struct Waiting {
	ticket: u64,
	hdr: lite::Group,
	/// Opened on arrival, so the group start is accounted for even if the stream fails, and
	/// held until the accept, so the subscription does not end before the group does.
	reading: Reading,
	/// Why the stream already ended, for the accept to end its group with.
	failed: Option<Failure>,
}

/// Why a group stream ended before its group did.
struct Failure {
	err: Error,
	/// This side's transport evicted the stream, rather than the peer resetting it.
	evicted: bool,
}

impl Failure {
	/// End the stream's `group`: given up if evicted, so a reader asks for it again.
	fn end(self, group: crate::recv::Group) {
		match self.evicted {
			true => group.evict(),
			false => {
				let _ = group.abort(self.err);
			}
		}
	}
}

/// What a group stream's header opened in its subscription's copy.
enum Open {
	Group(Opened),
	/// A one-shot SUBSCRIBE fill whose group is accepted in `GroupRecv` right before ingest,
	/// once SETUP has settled, so callers never observe a half-created group before its frames
	/// and Group State are read.
	Fill(Reading),
	/// Boxed: the rare arm, and the largest.
	Duplicate(Box<Duplicate>),
}

#[expect(clippy::large_enum_variant, reason = "transient return value matching Open")]
enum ReadyOpen {
	Group(Opened),
	Fill(Reading),
}

/// The track copy or one-shot fill owning an opened group stream.
enum OpenedTarget {
	Copy(Box<track::Producer>),
	Fill(track::FillReaders, i8),
}

/// A group stream's group, opened in its subscription's copy (or fill) for the stream to fill.
struct Opened {
	group: crate::recv::Group,
	target: OpenedTarget,
	framing: lite::Framing,
	reading: Reading,
}

/// A group stream duplicating a copy still arriving, such as another subscription's stream
/// feeding the same copy. It waits unread, which its stream credit bounds, and is discarded
/// if that copy finishes or takes the group if it fails.
struct Duplicate {
	/// The copy still arriving, whose readers wait while this holds it.
	arriving: track::Hold,
	track: track::Producer,
	/// Counted already, but parked while held: the copy it waits on arrives on another stream,
	/// which holds the end of whatever carries it, so a stall there never holds this one's.
	reading: Reading,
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
struct ParkWait(Arc<atomic::AtomicUsize>);

impl ParkWait {
	fn new(waits: &Arc<atomic::AtomicUsize>) -> Self {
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
	fn new(copy: Option<Accepted>, tail: kio::Producer<Tail>) -> Self {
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
	fn is_ready(&self) -> bool {
		!matches!(self.target, TrackTarget::Pending)
	}

	/// Give a single-group fill target to the subscription, unparking any waiting group streams.
	fn accept_fill(&mut self, fill: FillTarget) {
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
	fn take_fill_request(&mut self) -> Option<track::GroupFill> {
		match &mut self.target {
			TrackTarget::Fill(fill) => fill.request.take(),
			_ => None,
		}
	}

	/// Whether a fill entry still holds its unaccepted request.
	fn fill_pending(&self) -> bool {
		matches!(&self.target, TrackTarget::Fill(fill) if fill.request.is_some())
	}

	#[cfg(test)]
	fn accepted(producer: track::Producer, framing: lite::Framing, tail: kio::Producer<Tail>) -> Self {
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
	fn park(&mut self, hdr: &lite::Group, now: crate::clock::Instant) -> (kio::Consumer<SendCell<Parked>>, u64) {
		let reading = Reading::open(&self.tail, Some(hdr.key), now);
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
	fn refuse_duplicate(&self, hdr: &lite::Group, version: Version) -> Result<(), Error> {
		if !version.has_track_stream() || !self.tail.read().carries(hdr.key) {
			return Ok(());
		}
		if let Ok(mut tail) = self.tail.write() {
			tail.refuse();
		}
		Err(Error::Duplicate)
	}

	/// Give the copy to the subscription, opening the groups of the streams parked on it.
	fn accept(&mut self, copy: Accepted, version: Version, now: crate::clock::Instant) {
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
	fn unpark(&mut self, ticket: u64) -> Result<Open, Error> {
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
	fn withdraw(&mut self, ticket: u64, failure: Failure) {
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
	fn open(&mut self, hdr: &lite::Group, version: Version, now: crate::clock::Instant) -> Result<Open, Error> {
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

	fn open_fill(&mut self, hdr: &lite::Group, reading: Reading) -> Result<Opened, Error> {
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
	fn reopen(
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
	fn legacy_target(&self, name: &str) -> LegacyTarget {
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
			session: config.session,
			runtime: config.runtime,
			origin,
			recv_bandwidth: config.recv_bandwidth,
			self_origin,
			peer_node: config.peer_node,
			subscribes: Default::default(),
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
	fn note_end(&self, err: &Error) {
		let mut slot = self.ended.lock();
		if slot.is_none() {
			*slot = Some(err.clone());
		}
	}

	/// The recorded session end, or stream cancellation for a run dropped mid-session.
	fn end_reason(&self) -> Error {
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
	/// [`super::DEFAULT_COST`] when neither priced it, and to `0` on a version that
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
				.map(|cost| cost.unwrap_or(super::DEFAULT_COST)),
		}
	}

	/// Apply one received announce message to the origin and the per-stream
	/// bookkeeping in `run` and `announced`.
	fn handle_announce(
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
	fn start_announce(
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
	fn via(&self, responder: Option<crate::Hop>) -> crate::Hop {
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
	fn update_announce(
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
	fn remove_subscribe(&self, id: u64) {
		self.subscribes.lock().remove(&id);
	}

	/// Remove a subscription its publisher finished. On lite-05/06 it keeps routing its
	/// datagrams to its name's datagram track, which may register meanwhile, until the ends
	/// apply, which the returned consumer's close reports.
	fn finish_subscribe(&self, id: u64) -> Option<kio::Consumer<()>> {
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
	fn end_datagrams(&self) {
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
	fn route_datagram(&self, payload: bytes::Bytes) -> Result<Option<u64>, Error> {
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

	fn log_path<'a>(&'a self, path: &'a Path) -> crate::path::Rooted<'a> {
		crate::path::Rooted(self.origin.root(), path)
	}
}

/// The subscriber half's driver: the announce prefixes, the uni-stream accept
/// loop, PROBE feedback, datagrams, and the per-source serve machines. Only an
/// error ends it.
// Owns the active subscriptions for exactly as long as the driver. A dropped
// driver is how a cancelled session unwinds, so cleanup cannot depend on any
// poll returning Ready.
struct SubscriptionCleanup(Lock<HashMap<u64, TrackEntry>>, Lock<HashMap<u64, DatagramEntry>>);

impl SubscriptionCleanup {
	/// End every active subscription with the session's error. Group machines own
	/// their cleanup independently; this records the track's terminal state.
	///
	/// Even a subscription the publisher already ended aborts: finishing it before its tail
	/// settled would report what arrived as the whole track. Once the declared end settled,
	/// [`track::Producer::abort`] ends its readers cleanly instead. Before lite-05 the FIN
	/// is that end, declared here at the live edge since nothing more can arrive.
	fn abort(&self, err: &Error) {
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

pub(super) struct SubscriberDriver {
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
	sources: kio::Tasks<SourceServe>,
	uni: UniAccept,
	/// PROBE feedback; finishes quietly when unsupported or given up on.
	bandwidth: Option<RecvBandwidth>,
	/// Datagram receive; inert on a version or transport without datagrams.
	datagrams: Option<DatagramRecv>,
}

enum DiscoveryTasks {
	/// One machine per prefix, each woken independently. A clean publisher FIN retires
	/// its prefix, while only an error ends the session. Dropping a machine resets its
	/// stream and retracts its routes.
	Announces {
		tasks: kio::Tasks<AnnouncePrefix>,
		prefixes: HashMap<Path, kio::TaskKey>,
		/// The auth epoch last applied, so a new limit holds back or brings back routes.
		auth_epoch: u64,
	},
	/// Lite-07's one Announce Stream, kept separate from idle group/frame polls so
	/// they skip its channel polls and flushes.
	Routes {
		tasks: kio::Tasks<route_stream::RouteStream>,
		key: kio::TaskKey,
	},
}

impl SubscriberDriver {
	pub fn new(
		subscriber: Subscriber,
		early: Vec<Reader<crate::transport::boxed::RecvStream, Version>>,
		trailing: Option<Reader<crate::transport::boxed::RecvStream, Version>>,
		client: bool,
		publish: route_stream::Publish,
	) -> Self {
		// Lite03/04 mark no initial set, so a watch would read as synced before the peer
		// answers it. Asking for everything at connect keeps their discovery eager instead.
		let lazy = client && !matches!(subscriber.version, Version::Lite03 | Version::Lite04);
		Self {
			discovery: crate::discovery::Discovery::new(&subscriber.origin, lazy, subscriber.runtime.clone()),
			discovery_tasks: if subscriber.version.has_routes() {
				let mut tasks = kio::Tasks::new();
				let key = tasks.insert(route_stream::RouteStream::new(subscriber.clone(), publish));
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
					node: req.pin.as_ref().and_then(|(_, node)| *node),
					identity: req.pin.map(|(identity, _)| identity),
					source: req.source,
					handlers: req.handlers,
					route: None,
				},
			));
		}
		let _ = self.sources.poll(waiter);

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
struct UniAccept {
	subscriber: Subscriber,
	children: kio::Tasks<UniServe>,
}

impl UniAccept {
	fn new(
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

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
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

/// One accepted uni stream, dispatched on its first varint.
struct UniServe {
	subscriber: Subscriber,
	state: UniState,
}
enum UniState {
	/// Reading the stream's type.
	Start {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	/// Reading the peer's single SETUP message, recorded so capability-gated
	/// streams (PROBE) can consult it. lite-05+ only.
	Setup {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	SetupTrailing {
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	Group(Box<GroupRecv>),
	Done,
}

impl kio::Task for UniServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			tracing::debug!(%err, "error running uni stream");
			if matches!(err, Error::ProtocolViolation) {
				self.subscriber
					.session
					.clone()
					.close(crate::SessionError::ProtocolViolation.to_code(), &err.to_string());
			}
		}
		Poll::Ready(())
	}
}

impl UniServe {
	/// Abort the stream with the given error, wherever the reader currently lives.
	fn abort(&mut self, err: &Error) {
		match &mut self.state {
			UniState::Start { reader } | UniState::Setup { reader } | UniState::SetupTrailing { reader } => {
				reader.abort(err)
			}
			UniState::Group(recv) => recv.reader.abort(err),
			UniState::Done => {}
		}
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				UniState::Start { reader } => {
					// An unknown type is stopped, never the session's failure, so a later
					// version can add one.
					let version = self.subscriber.version;
					let typ = ready!(reader.poll_varint(waiter))?;
					let kind = match lite::DataType::try_from(typ) {
						Ok(lite::DataType::Setup) if version.has_setup_stream() => {
							// Two incomplete SETUPs are duplicates too.
							self.subscriber.peer_setup.claim()?;
							lite::DataType::Setup
						}
						Ok(lite::DataType::Announce) if version.has_routes() => lite::DataType::Announce,
						Ok(lite::DataType::Group) => lite::DataType::Group,
						_ => {
							reader.abort(&Error::Stream(crate::StreamError::NotSupported));
							return Poll::Ready(Ok(()));
						}
					};
					let UniState::Start { reader } = std::mem::replace(&mut self.state, UniState::Done) else {
						unreachable!()
					};
					self.state = match kind {
						lite::DataType::Group => {
							UniState::Group(Box::new(GroupRecv::new(self.subscriber.clone(), reader)))
						}
						lite::DataType::Setup => {
							let mut reader = reader;
							reader.set_priority(crate::priority::RECV_CONTROL);
							UniState::Setup { reader }
						}
						lite::DataType::Announce => {
							let mut reader = reader;
							// The route layer reads it, and closes the session on a second.
							reader.set_priority(crate::priority::RECV_CONTROL);
							let _ = self.subscriber.announce_streams.try_push(Box::new(reader));
							return Poll::Ready(Ok(()));
						}
					};
				}
				UniState::Setup { reader } => {
					let res = ready!(reader.poll_decode::<lite::setup::ReceivedSetup>(waiter));
					match res {
						Ok(setup) => {
							tracing::debug!(?setup, "received peer setup");
							self.subscriber.peer_setup.receive(setup)?;
							let UniState::Setup { reader } = std::mem::replace(&mut self.state, UniState::Done) else {
								unreachable!()
							};
							self.state = UniState::SetupTrailing { reader };
						}
						// The slot is claimed, so no other SETUP can arrive and the streams
						// waiting on it would hang. The session cannot continue.
						Err(err) => {
							tracing::debug!(%err, "failed to read peer setup");
							self.abort(&err);
							return Poll::Ready(Err(Error::ProtocolViolation));
						}
					}
				}

				UniState::SetupTrailing { reader } => return super::session::poll_trailing(reader, waiter),
				UniState::Group(recv) => {
					let res = ready!(recv.poll_serve(waiter));
					if let Err(err) = res {
						recv.forget_span();
						self.abort(&err);
					}
					return Poll::Ready(Ok(()));
				}
				UniState::Done => return Poll::Ready(Ok(())),
			}
		}
	}
}

/// Receives one GROUP stream into its subscription's track producer.
struct GroupRecv {
	subscriber: Subscriber,
	reader: Reader<crate::transport::boxed::RecvStream, Version>,
	state: GroupRecvState,
	/// Held while parked on the peer's SETUP, so a drain can tell it never arrives.
	setup_wait: Option<SetupWait>,
	/// Held while parked on the subscription's TRACK_INFO, so a drain reads it first.
	park_wait: Option<ParkWait>,
	/// The subscription and group a header named, until the group's span is accounted for.
	unspanned: Option<(u64, u64)>,
}

/// Counts one GROUP stream parked on the peer's SETUP for as long as it lives.
struct SetupWait(Arc<atomic::AtomicUsize>);

impl SetupWait {
	fn new(waits: &Arc<atomic::AtomicUsize>) -> Self {
		waits.fetch_add(1, atomic::Ordering::Relaxed);
		Self(waits.clone())
	}
}

impl Drop for SetupWait {
	fn drop(&mut self) {
		self.0.fetch_sub(1, atomic::Ordering::Relaxed);
	}
}

#[kio::machine(self.state: GroupRecvState)]
impl GroupRecv {
	/// The stream keeps its [unidentified](crate::priority::RECV_UNIDENTIFIED) rank until its
	/// header is read, and ranks [parked](crate::priority::RECV_PARKED) only while it waits
	/// unread, so a full window stops what holds the most first.
	fn new(subscriber: Subscriber, reader: Reader<crate::transport::boxed::RecvStream, Version>) -> Self {
		Self {
			subscriber,
			reader,
			state: GroupRecvState::Start,
			setup_wait: None,
			park_wait: None,
			unspanned: None,
		}
	}

	/// Lite-07: a stream the transport evicted after its header but before its span was
	/// accounted for discarded the GROUP_END that proved the starts inside the span, and the
	/// publisher, which may have seen its FIN acknowledged, never names them again: the
	/// subscription's tail stops vouching for them until the control stream names them again
	/// (see [`Tail::forget_span`]).
	fn forget_span(&self) {
		let Some((subscribe, key)) = self.unspanned else {
			return;
		};
		if !self.reader.evicted() || !self.subscriber.version.has_group_span() {
			return;
		}
		if let Some(entry) = self.subscriber.subscribes.lock().get(&subscribe)
			&& let Ok(mut tail) = entry.tail.write()
		{
			tail.forget_span(key, self.subscriber.runtime.now());
		}
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Decode GROUP before waiting on SETUP or TRACK_INFO: `lite::Group` does not depend on
		// SETUP, and reading it first lets us account for `hdr.key` in the subscription's tail
		// before parking, so a reset or eviction while parked never drops the group unaccounted.
		let hdr: lite::Group = wait!(Header => self.reader.poll_decode::<lite::Group>(waiter))?;
		// A SUBSCRIBE sent alongside its TRACK may be served before the TRACK_INFO that says
		// how to read it: the stream parks, unread, until the accept opens its group.
		let parked: Option<(kio::Consumer<SendCell<Parked>>, u64)> = {
			let mut subs = self.subscriber.subscribes.lock();
			let entry = subs.get_mut(&hdr.subscribe);
			if let Some(entry) = &entry {
				entry.refuse_duplicate(&hdr, self.subscriber.version)?;
			}
			// Only the stream carrying the group answers for its span.
			self.unspanned = Some((hdr.subscribe, hdr.key));
			match entry {
				Some(entry) if !entry.is_ready() => {
					self.park_wait = Some(ParkWait::new(&self.subscriber.park_waits));
					self.reader.set_priority(crate::priority::RECV_PARKED);
					Some(entry.park(&hdr, self.subscriber.runtime.now()))
				}
				_ => None,
			}
		};
		// Closed once the subscription went, which the lookup below reports.
		let accepted: Result<(), Error> = wait!(Accept => match parked {
			Some((parked, ticket)) => match parked.poll(waiter, |parked| match parked.opened.contains_key(ticket) {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(_) => Poll::Ready(Ok(())),
				// Unread meanwhile, so a reset or an eviction would otherwise go unseen, and an
				// evicted stream holds further eviction off until it is stopped.
				Poll::Pending => self.reader.poll_reset(waiter).map(Err),
			},
			None => Poll::Ready(Ok(())),
		});
		self.park_wait = None;
		if let (Err(err), Some((_, ticket))) = (&accepted, &parked)
			&& let Some(entry) = self.subscriber.subscribes.lock().get_mut(&hdr.subscribe)
		{
			let failure = Failure {
				err: err.clone(),
				evicted: self.reader.evicted(),
			};
			entry.withdraw(*ticket, failure);
		}
		accepted?;

		let open = {
			let mut subs = self.subscriber.subscribes.lock();
			let entry = subs
				.get_mut(&hdr.subscribe)
				.ok_or(Error::Stream(crate::StreamError::Cancel))?;
			match &parked {
				Some((_, ticket)) => entry.unpark(*ticket),
				None => entry.open(&hdr, self.subscriber.version, self.subscriber.runtime.now()),
			}
		};
		let mut open: Option<Open> = Some(open?);
		if matches!(open, Some(Open::Duplicate(_))) {
			self.reader.set_priority(crate::priority::RECV_PARKED);
		}
		// A duplicate of a copy still arriving waits, unread, for that copy to settle.
		let ready_open: ReadyOpen = wait!(Hold => loop {
			let mut duplicate = match open.take() {
				Some(Open::Group(opened)) => break Poll::Ready(Ok(ReadyOpen::Group(opened))),
				Some(Open::Fill(reading)) => break Poll::Ready(Ok(ReadyOpen::Fill(reading))),
				Some(Open::Duplicate(duplicate)) => duplicate,
				None => break Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			};
			duplicate.reading.park();
			if let Poll::Ready(err) = self.reader.poll_reset(waiter) {
				break Poll::Ready(Err(err));
			}
			if let Poll::Ready(err) = duplicate.track.poll_aborted(waiter) {
				break Poll::Ready(Err(err));
			}
			match duplicate.arriving.arriving().poll_closed(waiter) {
				Poll::Pending => {
					*open = Some(Open::Duplicate(duplicate));
					break Poll::Pending;
				}
				// The copy holds every frame, so this one only duplicates it. A whole copy's span
				// holds no other start, which this subscription accounts for as the copy's own
				// stream did for its subscription.
				Poll::Ready(Ok(())) => {
					if let Some(end) = duplicate.arriving.arriving().end() {
						duplicate
							.reading
							.account(hdr.key..end, self.subscriber.runtime.now());
						self.unspanned = None;
					}
					break Poll::Ready(Err(Error::Duplicate));
				}
				Poll::Ready(Err(_)) => {
					let subs = self.subscriber.subscribes.lock();
					let Some(entry) = subs.get(&hdr.subscribe) else {
						break Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)));
					};
					let Duplicate {
						arriving, mut reading, ..
					} = *duplicate;
					// Taking the group, this stream alone holds the end open for it.
					reading.resume();
					let reopened = entry.reopen(hdr, self.subscriber.version, reading, self.subscriber.runtime.now());
					// Released once the group is opened again, so the failed copy's readers
					// waiting on it find this copy.
					drop(arriving);
					match reopened {
						Ok(reopened) => *open = Some(reopened),
						Err(err) => break Poll::Ready(Err(err)),
					}
				}
			}
		})?;
		// Wait for the peer's SETUP only once `hdr.key` is accounted for, to know whether the
		// `ietf` extension's object records precede each frame.
		let ietf: Result<bool, Error> = wait!(Setup => {
			match self.subscriber.peer_setup.poll_ietf(waiter) {
				Poll::Ready(ietf) => {
					self.setup_wait = None;
					Poll::Ready(Ok(ietf))
				}
				Poll::Pending => {
					if self.setup_wait.is_none() {
						self.setup_wait = Some(SetupWait::new(&self.subscriber.setup_waits));
						self.reader.set_priority(crate::priority::RECV_PARKED);
					}
					// Unread meanwhile, so a reset or an eviction would otherwise go unseen.
					self.reader.poll_reset(waiter).map(Err)
				}
			}
		});
		let ietf = match ietf {
			Ok(ietf) => ietf,
			Err(err) => {
				// An evicted stream gives its opened group up, so a reader asks for it again.
				if self.reader.evicted()
					&& let ReadyOpen::Group(opened) = ready_open
				{
					opened.group.evict();
				}
				return Poll::Ready(Err(err));
			}
		};
		let opened = match ready_open {
			ReadyOpen::Group(opened) => opened,
			ReadyOpen::Fill(reading) => {
				let mut subs = self.subscriber.subscribes.lock();
				let entry = subs
					.get_mut(&hdr.subscribe)
					.ok_or(Error::Stream(crate::StreamError::Cancel))?;
				entry.open_fill(&hdr, reading)?
			}
		};
		let Opened {
			group,
			target,
			framing,
			reading,
		} = opened;
		let records: bool = ietf && framing.ietf.is_some();
		let (priority, order) = match &target {
			OpenedTarget::Copy(track) => track
				.policy()
				.map_or((0, Default::default()), |policy| (policy.priority, policy.order)),
			OpenedTarget::Fill(_, priority) => (*priority, Default::default()),
		};
		self.reader
			.set_priority(crate::priority::recv_group(priority, hdr.key, order));

		// The timescale came from TRACK_INFO, so frames decode immediately. No
		// SUBSCRIBE_OK to wait on.
		// Guarded: dropping this machine mid-group is a cancellation, not a clean end.
		let group: crate::recv::Group = group;
		let target: OpenedTarget = target;
		let clock = lite::Clock::new(self.subscriber.version, hdr.key, hdr.frame_start);
		let mut ingest: FrameIngest = FrameIngest::new(framing, records, hdr.frame_start, clock);
		let reading: Reading = reading;

		// Filling the group, bailing if the track or group dies first. The track or group
		// dying cancels the stream; the peer's own close arrives through the ingest's reads.
		let res = wait!(Serve => {
			if let OpenedTarget::Copy(track) = &target
				&& let Poll::Ready(err) = track.poll_aborted(waiter)
			{
				Poll::Ready(Err(err))
			} else if let Poll::Ready(err) = group.handle().poll_receive_error(waiter) {
				// If the entire stream up to FIN already arrived in the transport buffer, the
				// publisher may already have received the FIN ACK and retired the group stream,
				// so a STOP_SENDING would not trigger a re-sent skip. Drain locally to extract
				// GROUP_END without blocking or allocating; if more bytes are still on the wire,
				// STOP_SENDING reaches the live publisher stream and it re-sends the cut span.
				if self.subscriber.version.has_group_span()
					&& let Some(end) = ingest.try_drain_end(&mut self.reader, group.compressed(), group.handle().meta_format())
					&& group.handle().check_end(end).is_ok()
				{
					reading.account(hdr.key..end, self.subscriber.runtime.now());
					self.unspanned = None;
					if let OpenedTarget::Copy(track) = &target {
						track.skip_groups(hdr.key.saturating_add(1)..end);
					}
				}
				Poll::Ready(Err(err))
			} else {
				match ingest.poll(&mut self.reader, group, waiter) {
					Poll::Ready(res) => Poll::Ready(res),
					Poll::Pending => {
						if let OpenedTarget::Fill(readers, _) = &target
							&& readers.poll_unwanted(waiter).is_ready()
							&& group.handle().poll_unwanted(waiter).is_ready()
							&& group.handle().abort_unwanted(Error::Stream(crate::StreamError::Cancel))
						{
							Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
						} else {
							Poll::Pending
						}
					}
				}
			}
		});

		let res = match res {
			// Whole at a GROUP_END's end, else closed: every frame sent arrived. A whole group's
			// span holds no other start, so its stream accounts for those starts too, and the
			// track records them skipped, as its own publisher's append did.
			Ok(end) => {
				// Only a GROUP_END the group accepts accounts for its span: one below a frame it
				// holds is malformed, and names nothing. A bare FIN on a group that was capped
				// mid-group by a Position End marks the copy back-cut so switch-back fetches the
				// remaining frames rather than reusing the truncated slice.
				let capped = end.is_none()
					&& !ingest.saw_end_object()
					&& self.subscriber.version.has_group_end()
					&& self
						.subscriber
						.subscribes
						.lock()
						.get(&hdr.subscribe)
						.is_some_and(|entry| entry.is_capped(hdr.key));
				let ended = if capped { group.end_slice() } else { group.end(end) };
				if ended.is_ok()
					&& let Some(end) = end
				{
					reading.account(hdr.key..end, self.subscriber.runtime.now());
					self.unspanned = None;
					if let OpenedTarget::Copy(track) = &target {
						track.skip_groups(hdr.key.saturating_add(1)..end);
					}
				}
				ended
			}
			Err(err @ Error::Stream(crate::StreamError::Cancel)) => {
				let _ = group.abort(err);
				Ok(())
			}
			Err(err) => {
				tracing::debug!(%err, group = %group.key, "group error");
				match self.reader.evicted() {
					true => group.evict(),
					false => {
						let _ = group.abort(err.clone());
					}
				}
				Err(err)
			}
		};
		// Held until the group settles above, so a frame the track or group cut short
		// drops into an already-aborted group instead of reporting a loss.
		drop((ingest, reading));
		Poll::Ready(res)
	}
}

/// Pumps bare FRAME messages from a reader into a group producer: the wire
/// format shared by GROUP streams and FETCH responses.
pub(crate) struct FrameIngest {
	/// Whether frames carry the zigzag-delta timestamp prefix, in the track's timescale:
	/// lite-05+, except a scale-less lite-07 track, whose frames each take their group's start.
	framing: lite::Framing,
	/// The times the stream carried, which each FRAME's delta and GROUP_END count from.
	clock: lite::Clock,
	phase: IngestPhase,
	/// Where the stream's frames start, the first Object ID until a record names it.
	frame_start: u64,
	/// Whether no FRAME arrived yet, which GROUP_END may follow only partway into a group.
	empty: bool,
	/// `Some` once the Group State of the `ietf` extension arrived: every frame follows an
	/// object record.
	records: Option<RecordIngest>,
}

/// A group's object records on ingest, under the `ietf` extension.
struct RecordIngest {
	/// The Group State carried relay state. Otherwise every record is plain: its Object ID
	/// is the frame's index, with no properties and no END_OF_GROUP.
	relayed: bool,
	/// The Group State set EXTENSIONS, without which no record has properties.
	extensions: bool,
	/// The previous record's Object ID, `None` before the first.
	prior: Option<u64>,
	/// The record of the frame being read: its Object ID and properties block.
	///
	/// It is checked when the frame is created, which charges it to the cache, so a stalled
	/// stream holds only the bytes it read.
	pending: Option<(u64, bytes::Bytes)>,
}

enum IngestPhase {
	/// Reading the `ietf` extension's Group State.
	State,
	/// Reading the next object record. Stream end here means the group has no more objects.
	Object,
	/// Reading the record's properties block, whose size comes first.
	Properties { id: u64, end: bool, size: Option<usize> },
	/// The END_OF_GROUP record arrived, so only the stream end may follow.
	Ended,
	/// Lite-07: reading the `Payload Length`, the payload size plus one, which leads the
	/// frame, or 0 for GROUP_END. Stream end here means the group closed incomplete.
	Length,
	/// Lite-07: reading GROUP_END's `End`, the group's exclusive end as a delta from the
	/// stream's highest timestamp.
	GroupEnd,
	/// Lite-07: GROUP_END said where the group ends, so only the stream end may follow.
	Finished { end: u64 },
	/// Reading the timestamp delta (skipped when frames carry none), after the size on lite-07.
	/// Stream end here before lite-07 means the group has no more frames.
	Timing { size: Option<u64> },
	/// Reading a compressed Track's inflated size (lite-07), or skipped. Stream end here
	/// also ends the group on an untimed Track before lite-07, where nothing precedes it.
	Inflated {
		size: Option<u64>,
		timestamp: Option<Timestamp>,
	},
	/// Before lite-07: reading the frame size, which ends the header. Stream end here also
	/// ends the group (pre-lite-05, where there is no timing prefix to act as the sentinel).
	Size {
		timestamp: Option<Timestamp>,
		inflated: Option<u64>,
	},
	/// Waiting to admit the frame until the group's fastest reader leaves room for it.
	Admit { header: frame::Header },
	/// Streaming the frame payload.
	Payload { frame: frame::Producer },
}

impl FrameIngest {
	/// `records` when the session negotiated the `ietf` extension and a moq-transport
	/// publisher made the track, so the stream starts with a Group State. `clock` counts the
	/// stream's times from its group's start.
	pub(crate) fn new(framing: lite::Framing, records: bool, frame_start: u64, clock: lite::Clock) -> Self {
		Self {
			framing,
			clock,
			phase: match records {
				true => IngestPhase::State,
				false => Self::first_field(framing),
			},
			frame_start,
			empty: true,
			records: None,
		}
	}

	/// The phase that starts the next frame.
	fn next_frame(&self) -> IngestPhase {
		match self.records {
			Some(_) => IngestPhase::Object,
			None => Self::first_field(self.framing),
		}
	}

	/// The phase reading a FRAME's first field, after any object record.
	fn first_field(framing: lite::Framing) -> IngestPhase {
		match framing.length_first {
			true => IngestPhase::Length,
			false => IngestPhase::Timing { size: None },
		}
	}

	/// Whether an explicit IETF `END_OF_GROUP` record completed this stream.
	fn saw_end_object(&self) -> bool {
		matches!(self.phase, IngestPhase::Ended)
	}

	/// The header of the frame whose fields were just read, checking the object record that
	/// preceded it under the `ietf` extension.
	fn header(
		&mut self,
		group: &mut crate::recv::Group,
		timestamp: Option<Timestamp>,
		inflated: Option<u64>,
		size: u64,
	) -> Result<IngestPhase, Error> {
		// A frame that says nothing a plain frame would not keeps no fields.
		let fields = match &mut self.records {
			Some(records) => {
				let (id, block) = records.pending.take().expect("a record precedes each frame");
				let lite::ietf::Decoded {
					properties,
					gap,
					fin_tie,
				} = lite::ietf::decode_properties(&block, self.framing)?;
				let plain = id == group.frame_count() as u64 && properties.is_empty();
				if !plain && !records.relayed {
					return Err(Error::MalformedTrack);
				}
				// Only a frame we accept names the keys below its group.
				group.mark_gap(id, gap)?;
				if let Some(tie) = fin_tie {
					let end = group
						.key
						.checked_add(id)
						.and_then(|sum| sum.checked_sub(tie))
						.ok_or(Error::MalformedTrack)?;
					let stamp = timestamp.ok_or(Error::MalformedTrack)?;
					if size != 0
						|| inflated.is_some_and(|size| size != 0)
						|| ((!self.empty || self.frame_start != 0) && stamp.value() != end)
					{
						return Err(Error::MalformedTrack);
					}
					group
						.handle()
						.set_group_fin(end, crate::model::object::Fields { id, properties })?;
					return Ok(IngestPhase::Object);
				}
				(!plain).then(|| Arc::new(crate::model::object::Fields { id, properties }))
			}
			None => None,
		};
		let timestamp = Timestamp::received(timestamp, group.key);
		self.empty = false;
		Ok(IngestPhase::Admit {
			header: frame::Header {
				info: frame::Info { size, timestamp },
				fields,
				inflated,
			},
		})
	}

	/// Read a frame header varint. EOF may end a plain group only at a frame's
	/// first field (`boundary`); a truncated header is an error.
	fn poll_header_varint<R: crate::transport::poll::RecvStream>(
		&self,
		reader: &mut Reader<R, Version>,
		boundary: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<u64>, Error>> {
		if boundary && self.records.is_none() {
			reader.poll_varint_maybe(waiter)
		} else {
			reader.poll_varint(waiter).map_ok(Some)
		}
	}

	/// `Ready(Ok(end))` once the stream FINs on a frame boundary, with the group's end when a
	/// GROUP_END preceded the FIN. The caller finishes, closes, or aborts the group; a frame
	/// cut short mid-payload was already aborted here with the reason.
	pub(crate) fn poll<R: crate::transport::poll::RecvStream + crate::coding::Pause>(
		&mut self,
		reader: &mut Reader<R, Version>,
		group: &mut crate::recv::Group,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<u64>, Error>> {
		let mut budget = kio::coop::Budget::new(32);
		loop {
			match &mut self.phase {
				IngestPhase::State => {
					let state = ready!(reader.poll_varint(waiter))?;
					let wire = lite::ietf::decode_state(state, self.frame_start)?;
					let relayed = wire.is_some();
					let extensions = wire.as_ref().is_some_and(|wire| wire.extensions);
					if let Some(wire) = wire {
						group.set_wire(wire)?;
					}
					self.records = Some(RecordIngest {
						relayed,
						extensions,
						prior: None,
						pending: None,
					});
					self.phase = IngestPhase::Object;
				}
				IngestPhase::Object => {
					let Some(code) = ready!(reader.poll_varint_maybe(waiter))? else {
						return Poll::Ready(Ok(group.handle().group_fin()));
					};
					let records = self.records.as_mut().expect("the Group State came first");
					let (id, end) = lite::ietf::decode_object(records.prior, code)?;
					if records.prior.is_none()
						&& let Some(mut wire) = group.wire()
					{
						wire.first_id = id;
						group.set_wire(wire)?;
					}
					records.prior = Some(id);
					self.phase = IngestPhase::Properties { id, end, size: None };
				}
				IngestPhase::Properties { id, end, size } => {
					let len = match size {
						Some(len) => *len,
						None => {
							let len = ready!(reader.poll_varint(waiter))?;
							if len > lite::ietf::MAX_PROPERTIES as u64 {
								return Poll::Ready(Err(Error::BoundsExceeded(crate::coding::BoundsExceeded)));
							}
							*size.insert(len as usize)
						}
					};
					let block = ready!(reader.poll_read_exact(waiter, len))?;
					let (id, end) = (*id, *end);
					let records = self.records.as_mut().expect("the Group State came first");
					if (end && !records.relayed) || (!block.is_empty() && !records.extensions) {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					if end {
						let decoded = lite::ietf::decode_end(&block, self.framing)?;
						group.mark_gap(id, decoded.gap)?;
						group.set_end_object(crate::model::object::Fields {
							id,
							properties: decoded.properties,
						})?;
						self.phase = IngestPhase::Ended;
					} else {
						records.pending = Some((id, block));
						self.phase = Self::first_field(self.framing);
					}
				}
				IngestPhase::Ended => {
					if ready!(reader.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					return Poll::Ready(Ok(group.handle().group_fin()));
				}
				IngestPhase::Length => {
					let Some(length) = ready!(self.poll_header_varint(reader, true, waiter))? else {
						return Poll::Ready(Ok(None));
					};
					// 0 is GROUP_END, where a frame would start. Under object records a record
					// precedes every FRAME, and the group's end is the stream's.
					let Some(size) = length.checked_sub(1) else {
						if self.records.is_some() {
							return Poll::Ready(Err(Error::MalformedTrack));
						}
						self.phase = IngestPhase::GroupEnd;
						continue;
					};
					// A metadata FRAME without a size starts with its record type 1.
					if group.handle().timestamps_only() && length != 1 {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					self.phase = IngestPhase::Timing { size: Some(size) };
				}
				IngestPhase::GroupEnd => {
					// A group starts at its first frame, so a stream from frame 0 carries one.
					if self.empty && self.frame_start == 0 && !group.handle().timestamps_only() {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					let delta = ready!(reader.poll_varint(waiter))?;
					let end = self
						.clock
						.end(delta)
						.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
					self.phase = IngestPhase::Finished { end };
				}
				IngestPhase::Finished { end } => {
					let end = *end;
					if ready!(reader.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					return Poll::Ready(Ok(Some(end)));
				}
				IngestPhase::Timing { size } => {
					let size = *size;
					if !self.framing.stamped() {
						self.phase = IngestPhase::Inflated { size, timestamp: None };
						continue;
					}
					// Lite-05/06's timestamp delta is read and dropped: their copy is scale-less, so
					// each frame takes its group's key. It doubles as the per-frame sentinel.
					if self.clock.dropped() {
						let Some(_) = ready!(self.poll_header_varint(reader, size.is_none(), waiter))? else {
							return Poll::Ready(Ok(None));
						};
						self.phase = IngestPhase::Inflated { size, timestamp: None };
						continue;
					}
					let next = match self.clock.implicit() {
						true => self.clock.decode_implicit(),
						false => {
							// Before lite-07 the timestamp delta doubles as the per-frame sentinel.
							let Some(raw) = ready!(self.poll_header_varint(reader, size.is_none(), waiter))? else {
								return Poll::Ready(Ok(None));
							};
							self.clock
								.decode_delta(raw)
								.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?
						}
					};
					let scale = self.framing.timescale.expect("only a timed track is stamped");
					let timestamp = Timestamp::new(next, scale)
						.map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
					self.phase = IngestPhase::Inflated {
						size,
						timestamp: Some(timestamp),
					};
				}
				IngestPhase::Inflated { size, timestamp } => {
					let (size, timestamp) = (*size, *timestamp);
					// Only a compressed Track carries it, and only lite-07 can mark one. A
					// metadata copy's FRAME carries none, its length being the plain size.
					let inflated = match group.compressed() {
						true => {
							let boundary = size.is_none() && !self.framing.stamped();
							let Some(inflated) = ready!(self.poll_header_varint(reader, boundary, waiter))? else {
								return Poll::Ready(Ok(None));
							};
							Some(inflated)
						}
						false => None,
					};
					let Some(size) = size else {
						self.phase = IngestPhase::Size { timestamp, inflated };
						continue;
					};
					self.phase = self.header(group, timestamp, inflated, size)?;
				}
				IngestPhase::Size { timestamp, inflated } => {
					let (timestamp, inflated) = (*timestamp, *inflated);
					let boundary = !self.framing.stamped() && !group.compressed();
					let Some(size) = ready!(self.poll_header_varint(reader, boundary, waiter))? else {
						return Poll::Ready(Ok(None));
					};
					self.phase = self.header(group, timestamp, inflated, size)?;
				}
				IngestPhase::Admit { header } => {
					ready!(reader.poll_admit(waiter, group, header))?;
					let IngestPhase::Admit { header } = std::mem::replace(&mut self.phase, IngestPhase::Length) else {
						unreachable!()
					};
					if group.is_meta() {
						// A metadata FRAME is its header alone: no payload follows it.
						group.write_header(header)?;
						self.phase = self.next_frame();
						ready!(budget.poll_yield(waiter));
						continue;
					}
					// `create_object` is the allocation chokepoint: it rejects an oversized
					// `size` and allocates up front only within the origin's budget, so no
					// pre-check is needed. No wire timestamp (pre-lite-05) means an untimed
					// frame. A compressed frame stores the slice as it arrives, its inflated
					// size checked against the same limits before anything inflates.
					let frame = group.create_object(header)?;
					self.phase = IngestPhase::Payload { frame };
				}
				IngestPhase::Payload { frame } => {
					let failed = ready!(reader.poll_read_frame(waiter, frame)).err();

					let next = self.next_frame();
					let IngestPhase::Payload { frame } = std::mem::replace(&mut self.phase, next) else {
						unreachable!()
					};
					match failed {
						None => group.restore(frame.finish()?),
						Some(err) => {
							// Fail the group with the reason, not the Drop fallback's
							// generic `Dropped`; the peer's reset unless the transport
							// evicted the stream here.
							match reader.evicted() {
								true => frame.evict(),
								false => frame.abort_received(err.clone()),
							}
							return Poll::Ready(Err(err));
						}
					}
					// An empty frame is a few bytes, so a peer keeping them ready must not
					// hold the session's other tasks.
					ready!(budget.poll_yield(waiter));
				}
			}
		}
	}

	/// Synchronously drain any already-buffered lite-07 frames to extract a trailing `GROUP_END`
	/// without allocating or blocking. Returns `Some(end)` only when the entire stream up to
	/// `GROUP_END` + `FIN` is already buffered locally; returns `None` if more bytes are still on
	/// the wire (in which case stopping the stream sends `STOP_SENDING` to the still-live
	/// publisher stream).
	fn try_drain_end<R: crate::transport::poll::RecvStream>(
		&mut self,
		reader: &mut Reader<R, Version>,
		compressed: bool,
		meta: Option<crate::meta::Format>,
	) -> Option<u64> {
		if self.records.is_some() || !self.framing.length_first {
			return None;
		}
		let noop = kio::Waiter::noop();
		let mut max_ts = 0u64;
		// Whether no frame began: a stream from frame 0 carries one before GROUP_END.
		let mut empty = self.empty && matches!(self.phase, IngestPhase::Length);
		// A partial frame owns the writer. Leave it in the ingest until the receiver has
		// committed the abort reason, or dropping it here would cancel the group first.
		let mut skip = 0;
		let mut phase = match &self.phase {
			IngestPhase::Payload { frame } => {
				skip = frame.remaining() as u64;
				IngestPhase::Length
			}
			IngestPhase::Admit { header } => {
				if header.info.timestamp.scale().is_some() {
					max_ts = max_ts.max(header.info.timestamp.value());
				}
				// A metadata FRAME paused to admit has no payload behind it to skip.
				if meta.is_none() {
					skip = header.info.size;
				}
				IngestPhase::Length
			}
			_ => std::mem::replace(&mut self.phase, IngestPhase::Length),
		};
		loop {
			if skip > 0 {
				match reader.poll_skip(&noop, &mut skip) {
					Poll::Ready(Ok(())) => continue,
					Poll::Ready(Err(_)) | Poll::Pending => return None,
				}
			}
			match phase {
				IngestPhase::Length => match reader.poll_varint_maybe(&noop) {
					Poll::Ready(Ok(Some(0))) => phase = IngestPhase::GroupEnd,
					Poll::Ready(Ok(Some(length))) => {
						if meta == Some(crate::meta::Format::Times) && length != 1 {
							return None;
						}
						empty = false;
						phase = IngestPhase::Timing { size: Some(length - 1) };
					}
					Poll::Ready(Ok(None)) | Poll::Ready(Err(_)) | Poll::Pending => return None,
				},
				IngestPhase::Timing { size } => {
					if self.framing.stamped() {
						let next = match self.clock.implicit() {
							true => self.clock.decode_implicit(),
							false => {
								let Poll::Ready(Ok(delta)) = reader.poll_varint(&noop) else {
									return None;
								};
								self.clock.decode_delta(delta)?
							}
						};
						max_ts = max_ts.max(next);
					}
					phase = IngestPhase::Inflated { size, timestamp: None };
				}
				IngestPhase::Inflated { size, timestamp } => {
					let size = size?;
					if let Some(ts) = timestamp {
						max_ts = max_ts.max(ts.value());
					}
					if compressed {
						let Poll::Ready(Ok(_)) = reader.poll_varint(&noop) else {
							return None;
						};
					}
					// A metadata FRAME has no payload to skip.
					skip = if meta.is_some() { 0 } else { size };
					phase = IngestPhase::Length;
				}
				IngestPhase::GroupEnd => {
					if empty && self.frame_start == 0 && meta != Some(crate::meta::Format::Times) {
						return None;
					}
					let Poll::Ready(Ok(delta)) = reader.poll_varint(&noop) else {
						return None;
					};
					let end = self.clock.end(delta)?;
					if end < max_ts {
						return None;
					}
					phase = IngestPhase::Finished { end };
				}
				IngestPhase::Finished { end } => {
					if end < max_ts {
						return None;
					}
					return match reader.poll_has_more(&noop) {
						Poll::Ready(Ok(false)) => Some(end),
						_ => None,
					};
				}
				_ => return None,
			}
		}
	}
}

/// Receives QUIC datagrams and routes each to its subscription's track producer
/// (lite-05 §6.4).
///
/// A decode error or an unknown subscribe id drops that datagram without tearing
/// down the session (best-effort); only a transport-level failure ends the loop.
struct DatagramRecv {
	subscriber: Subscriber,
	enabled: bool,
	/// The datagrams with no known track before the sources ran, routed once they have. At
	/// most one pass's budget, and empty again by the end of each driver poll.
	held: Vec<bytes::Bytes>,
	/// Whether the last pass read the transport's queue empty, or the receive ended, rather
	/// than stopping at its budget.
	caught_up: bool,
}

impl DatagramRecv {
	fn new(subscriber: Subscriber) -> Self {
		let enabled = subscriber.version.has_datagrams() && subscriber.session.max_datagram_size() > 0;
		Self {
			subscriber,
			enabled,
			held: Vec::new(),
			caught_up: true,
		}
	}

	/// Route the ready datagrams. With `hold`, before the sources run, keep each with no known
	/// track: its answer may be among what they decode. The pass after them, in the same
	/// driver poll, routes those first, then the rest, dropping and counting each that still
	/// finds no track.
	fn poll(&mut self, waiter: &kio::Waiter, hold: bool) -> Poll<Result<(), Error>> {
		if !self.enabled {
			return Poll::Ready(Ok(()));
		}
		if !hold {
			for payload in std::mem::take(&mut self.held) {
				self.route(payload, false);
			}
		}
		// A peer keeping datagrams ready must not hold the session's other tasks, and bounds
		// what the first pass holds.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			self.caught_up = false;
			ready!(budget.poll_yield(waiter));
			self.caught_up = true;
			let payload = match ready!(self.subscriber.session.poll_recv_datagram(waiter)) {
				Ok(payload) => payload,
				Err(err) => {
					// The session ends without the sources' answers: what is held finds no track.
					for payload in std::mem::take(&mut self.held) {
						self.route(payload, false);
					}
					return Poll::Ready(Err(Error::from_transport(err)));
				}
			};
			self.route(payload, hold);
		}
	}

	/// Route one datagram, holding it with `hold` when its track isn't known yet.
	fn route(&mut self, payload: bytes::Bytes, hold: bool) {
		match self.subscriber.route_datagram(payload.clone()) {
			Ok(None) => {}
			Ok(Some(_)) if hold => self.held.push(payload),
			Ok(Some(subscribe)) => {
				self.subscriber
					.datagrams_unrouted
					.fetch_add(1, atomic::Ordering::Relaxed);
				tracing::debug!(subscribe, "dropping datagram for a subscription with no datagram track");
			}
			Err(err) => tracing::debug!(%err, "dropping datagram"),
		}
	}
}

/// Opens a PROBE stream on demand while a consumer is interested, and sends it the
/// viewers' target when the peer probes up to one.
///
/// Loops forever: wait for a consumer, race the probe stream against the
/// consumer leaving, then loop back. Transport errors stay per-stream; malformed
/// control bytes end the session.
struct RecvBandwidth {
	subscriber: Subscriber,
	state: BandwidthState,
	/// The viewers' target, followed only once the peer advertised `Increase`.
	target: Option<bandwidth::Target>,
	/// The target last read from it.
	wanted: bandwidth::Rate,
}
enum BandwidthState {
	/// lite-05+ negotiates probing: only open a PROBE stream if the peer
	/// advertised it (Report or higher) in its SETUP. Older versions have no
	/// SETUP, so probe is always available there.
	Gate,
	/// Wait until at least one consumer is interested in the estimate.
	WaitUsed,
	/// Race the last consumer leaving against the probe stream ending. Boxed, so a session
	/// nobody reads the estimate of keeps no room for the stream.
	Probing(Box<ProbeStream>),
}

impl RecvBandwidth {
	fn new(subscriber: Subscriber) -> Self {
		Self {
			subscriber,
			state: BandwidthState::Gate,
			target: None,
			wanted: bandwidth::Rate::ZERO,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				BandwidthState::Gate => {
					if self.subscriber.recv_bandwidth.is_none() {
						return Poll::Ready(Ok(()));
					}
					if self.subscriber.version.has_setup_stream() {
						let level = ready!(self.subscriber.peer_setup.poll_probe_level(waiter));
						if level < lite::ProbeLevel::Report {
							tracing::debug!("peer does not support probing; skipping probe stream");
							return Poll::Ready(Ok(()));
						}
						// A Report-level peer ignores a target, so only a peer that probes is sent one.
						if level >= lite::ProbeLevel::Increase {
							self.target = Some(self.subscriber.viewers.target());
						}
					}
					self.state = BandwidthState::WaitUsed;
				}
				BandwidthState::WaitUsed => {
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					match ready!(bandwidth.poll_wanted_changed(waiter, false)) {
						Ok(_) => self.state = BandwidthState::Probing(Box::new(ProbeStream::new(&self.subscriber))),
						Err(_) => return Poll::Ready(Ok(())),
					}
				}
				BandwidthState::Probing(probe) => {
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					match bandwidth.poll_wanted_changed(waiter, true) {
						// Loop back: a new consumer may arrive later. Dropping the probe
						// machine resets its stream, and clearing the estimate keeps that
						// consumer from reading a stale rate before the new stream reports.
						Poll::Ready(Ok(_)) => {
							let _ = bandwidth.set(None);
							self.state = BandwidthState::WaitUsed;
							continue;
						}
						// The channel closed: give up for the rest of the session.
						Poll::Ready(Err(_)) => return Poll::Ready(Ok(())),
						Poll::Pending => {}
					}
					if let Some(target) = &mut self.target {
						while let Poll::Ready(rate) = target.poll_changed(waiter) {
							self.wanted = rate;
						}
					}
					if let Err(err) = ready!(probe.poll(waiter, self.wanted)) {
						tracing::debug!(%err,"probe stream ended");
					}
					// The stream ended (peer FIN'd or errored). Don't hammer an
					// uncooperative peer; give up for the rest of the session, and
					// clear the estimate so consumers don't keep reading its last rate.
					let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated above");
					let _ = bandwidth.set(None);
					return Poll::Ready(Ok(()));
				}
			}
		}
	}
}

/// One PROBE stream: send the type, then feed the peer's estimates into the
/// bandwidth producer until it FINs, sending each new target along the way.
struct ProbeStream {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	subscriber: Subscriber,
	session: Transport,
	state: ProbeState,
	/// The target last sent; zero sends none.
	sent: bandwidth::Rate,
}

#[kio::machine(self.state: ProbeState)]
impl ProbeStream {
	fn new(subscriber: &Subscriber) -> Self {
		Self {
			open: Default::default(),
			subscriber: subscriber.clone(),
			session: subscriber.session.clone(),
			state: ProbeState::Start,
			sent: bandwidth::Rate::ZERO,
		}
	}

	/// Run the stream, sending `target` whenever it differs from the last one sent.
	fn poll(&mut self, waiter: &kio::Waiter, target: bandwidth::Rate) -> Poll<Result<(), Error>> {
		let mut stream: Stream<Transport, Version> = wait!(Open => {
			// Probe is best-effort telemetry; a session that is going away
			// has no use for a new estimate, so skip it rather than erroring.
			if self.subscriber.draining.going_away.is_set() {
				return Poll::Ready(Ok(()));
			}
			Stream::poll_open_with_log(&self.session, &mut self.open, self.subscriber.version, waiter, self.session.control_log())
		})?
		.with_stats(self.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Probe)?;
		wait!(Send => stream.writer.poll_flush(waiter))?;
		Poll::Ready(wait!(Read => {
			// Deliver the target without holding up the estimates behind it. Only a flushed
			// writer takes the next one, so a peer that stops reading holds one target, and
			// the latest is sent once it drains.
			if let Poll::Ready(res) = stream.writer.poll_flush(waiter) {
				res?;
				if target != self.sent {
					// Zero reads as unknown on the wire, which retracts the last target.
					let bitrate = (target > bandwidth::Rate::ZERO).then_some(target.as_bps());
					stream.writer.buffer(&lite::Probe { bitrate, rtt: None })?;
					self.sent = target;
					if let Poll::Ready(res) = stream.writer.poll_flush(waiter) {
						res?;
					}
				}
			}
			let bandwidth = self.subscriber.recv_bandwidth.as_ref().expect("gated by RecvBandwidth");
			// Each estimate wakes every reader, so a peer streaming them must not hold
			// the session's other tasks.
			let mut budget = kio::coop::Budget::new(32);
			loop {
				ready!(budget.poll_yield(waiter));
				let Some(probe) = ready!(stream.reader.poll_recv::<lite::Probe>(waiter)).optional(&self.subscriber.session)? else {
					break Poll::Ready(Ok(()));
				};
				bandwidth.set(probe.bitrate.map(bandwidth::Rate::from_bps))?;
			}
		}))
	}
}

/// One announce-interest stream: sends the ANNOUNCE_REQUEST for a prefix, then
/// feeds every received announce into the origin. Only its *error* ends the
/// session; a publisher FIN is a clean end for the prefix alone.
struct AnnouncePrefix {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	subscriber: Subscriber,
	/// The prefix discovery wants, which keys the machine.
	prefix: Path,
	state: PrefixState,
	/// Holds the origin's announce consumers under the prefix unsynced
	/// until the peer's initial set is in. Dropped at the boundary the version
	/// marks, or with the stream.
	snapshot: Option<crate::model::Snapshot>,
	/// What the peer advertises on the stream, outside its state so [`limit`] reaches it.
	announced: Announced,
}

/// Apply a new limit to every announce stream of a session: hold back what the peer may no
/// longer publish to us, then bring back what it may again. The peer still holds each
/// advertisement either way.
///
/// The streams share the session's announce cap, so all of them give places back before any
/// takes more, and a limit that moves places between routes fits whatever order they are in.
fn limit(permit: &crate::auth::Permit, streams: &mut [AnnouncePrefix]) -> Result<(), Error> {
	for stream in streams.iter_mut() {
		stream.announced.withhold(permit, &stream.subscriber);
	}
	for stream in streams {
		stream.announced.restore(permit, &stream.subscriber)?;
	}
	Ok(())
}

impl kio::Task for AnnouncePrefix {
	type Output = Result<(), Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let res = ready!(AnnouncePrefix::poll(self, waiter));
		if res.is_err() {
			// Ending the session, this drops a set the peer never delivered before the session's
			// close says why.
			self.subscriber.origin.unsync();
		}
		Poll::Ready(res)
	}
}

/// The announce-decode loop's state.
struct PrefixRun {
	responder_origin: Option<crate::Hop>,
	/// What we charge every announcement arriving on this stream. Resolved once:
	/// it comes from the connect config or the peer's SETUP, neither of which
	/// changes for the life of the session.
	link_cost: u64,
	// Lite06+: announce ids. Each received `active` implicitly assigns the next
	// per-stream ordinal; `ended`/`restart` reference it instead of repeating the
	// path, and lite-07 bases name it too. Tracked even for announces we drop
	// locally (reflected loops), since the sender doesn't know we dropped them.
	decoder: lite::AnnounceDecoder,
	/// Lite05+: the ANNOUNCE_STARTs of the initial set still to read. Anything else
	/// before them, or the stream ending, cuts the counted set short.
	initial: u64,
}

#[kio::machine(self.state: PrefixState)]
impl AnnouncePrefix {
	/// `snapshot` was taken when the prefix was first wanted, so a consumer of the
	/// origin never reads as synced before the request even goes out.
	fn new(subscriber: Subscriber, prefix: Path, snapshot: crate::model::Snapshot) -> Self {
		Self {
			open: Default::default(),
			announced: Announced::new(subscriber.announces.clone(), subscriber.minted.clone()),
			subscriber,
			prefix,
			state: PrefixState::Start,
			snapshot: Some(snapshot),
		}
	}

	/// Fails the session on any error, [`Error::TooManyRequests`] included: a peer
	/// announcing more than the session allows loses the session.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Opening the control stream (after the GOAWAY gate).
		let mut stream: Stream<Transport, Version> = wait!(Open => Stream::poll_open(
			&self.subscriber.session,
			&mut self.open,
			self.subscriber.version,
			waiter
		))?
		.with_stats(self.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Announce)?;
		// Lite04/05: ask the peer to filter out announces that already passed
		// through us, so the reflected ones never hit the wire. Encoding drops
		// this on every other version, where start_announce below is the only
		// filter.
		stream.writer.buffer(&lite::AnnounceRequest {
			prefix: self.prefix.clone(),
			exclude_hop: self.subscriber.self_origin,
		})?;
		wait!(Send => stream.writer.poll_flush(waiter))?;

		let version: Version = self.subscriber.version;
		// Lite03/04 mark no initial set, so the request going out is the best
		// boundary. Lite01/02 use ANNOUNCE_INIT, lite05/06 a count.
		if !version.has_announce_ok()
			&& !matches!(version, Version::Lite01 | Version::Lite02)
			&& let Some(snapshot) = self.snapshot.take()
		{
			snapshot.land_unmarked();
		}

		// Lite05+: reading the publisher's ANNOUNCE_OK.
		let ok = wait!(ReadOk => match self.subscriber.version.has_announce_ok() {
			true => stream.reader.poll_recv::<lite::AnnounceOk>(waiter).map(|msg| msg.announce().required(&self.subscriber.session)).map_ok(Some),
			false => Poll::Ready(Ok(None)),
		})?;
		// The publisher reports its own origin id, which we stamp onto every received
		// Announce's hop chain since it no longer does so itself. A peer may legally
		// report id 0 (no identity). Keep it: the assigned identity stays on `via` and
		// is never forwarded as a hop. Lite05/06 mark the initial set by count, the
		// ANNOUNCE_STARTs the publisher counted into it.
		let (responder_origin, initial): (Option<crate::Hop>, u64) = match ok {
			Some(ok) => {
				if ok.active == 0 {
					self.snapshot = None;
				}
				(Some(ok.origin), ok.active)
			}
			None => (None, 0),
		};

		// Waiting for the link cost (may block on the peer's SETUP).
		let link_cost: u64 = wait!(Cost => self.subscriber.poll_link_cost(waiter));
		let mut run: PrefixRun = PrefixRun {
			responder_origin,
			link_cost,
			decoder: lite::AnnounceDecoder::default(),
			initial,
		};
		self.announced.draining = self.subscriber.draining.is_set();

		// Lite01/02 send the initial set as one ANNOUNCE_INIT message, so they
		// read that before the update stream. Every other version streams it as
		// ordinary announces. Each suffix takes an announce slot, so a set past
		// what is left of the budget is refused before it is decoded.
		let init = wait!(ReadInit => match self.subscriber.version {
			Version::Lite01 | Version::Lite02 => {
				let budget = self.announced.slots.available();
				stream
					.reader
					.poll_recv_with(waiter, |r| lite::AnnounceInit::decode_within(r, *version, budget)).map(|msg| msg.announce().required(&self.subscriber.session))
					.map_ok(Some)
			}
			_ => Poll::Ready(Ok(None)),
		})?;
		if let Some(init) = init {
			for suffix in init.suffixes {
				let path = self.prefix.join(&suffix)?;
				// Lite01/02 don't carry hop information; the broadcast starts with
				// an empty chain and an unpriced link. Stats are attributed in the
				// model when this enters the origin via `route`.
				self.subscriber.start_announce(
					path,
					None,
					crate::Hops::new(),
					crate::origin::Cost::UNKNOWN,
					0,
					run.responder_origin,
					&mut self.announced,
				)?;
			}
			self.snapshot = None;
		}

		// Streaming announce updates.
		Poll::Ready(wait!(Run => {
			// A draining peer usually stops announcing, and a stale one says nothing at all,
			// so react to the signal itself; waiting for another message would leave the
			// route primary until the session finally closed.
			while let Poll::Ready(draining) = self.subscriber.draining.poll_changed(waiter, self.announced.draining) {
				self.announced.drain(draining);
			}
			// Each announce routes into the origin, so a peer streaming them must not hold
			// the session's other tasks. A yield has woken the task, and this arm always
			// ends Pending, so the routes below are still served this turn.
			let mut budget = kio::coop::Budget::new(32);
			while budget.poll_yield(waiter).is_ready() {
				match stream.reader.poll_recv::<lite::AnnounceBroadcast>(waiter).map(|msg| msg.announce().optional(&self.subscriber.session)) {
					Poll::Ready(Ok(Some(announce))) => {
						if run.initial > 0 {
							match announce {
								lite::AnnounceBroadcast::Active { .. } => run.initial -= 1,
								// An unknown type is no change, so it neither counts nor cuts.
								lite::AnnounceBroadcast::Skipped => {}
								_ => return Poll::Ready(Err(Error::ProtocolViolation)),
							}
						}
						self.subscriber.handle_announce(&self.prefix, announce, run, &mut self.announced)?;
						// Released only once the last counted route is in the origin.
						if run.initial == 0 {
							self.snapshot = None;
						}
					}
					Poll::Ready(Ok(None)) if run.initial > 0 => {
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					Poll::Ready(Ok(None)) => {
						// The publisher FINed: it has nothing (more) to announce for this
						// prefix (e.g. a publish-only peer). That's a clean completion of
						// this announce stream, not a session error, so finish our side
						// and return Ok. Tearing down only the announce stream is correct
						// since no further progress can be made, but we must not
						// propagate an error that would kill the whole connection.
						stream.writer.finish().ok();
						return Poll::Ready(Ok(()));
					}
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => break,
				}
			}
			// Serve the routes whose request queue woke, including any attached
			// above. Each route parks on its own waker, so the rest cost nothing.
			self.announced.poll_serve(&self.subscriber, waiter);
			Poll::Pending
		}))
	}
}

/// A source the announce half minted for one requested path, for the driver to serve.
struct MintedSource {
	path: Path,
	/// The identity the route announced, asked for on every request.
	identity: Option<crate::Identity>,
	/// The node every request names (lite-07), or none to let the peer select.
	node: Option<crate::route::NodeName>,
	source: crate::model::broadcast::SourceGuard,
	/// The source's handlers, registered before its requester could ask it for anything.
	handlers: crate::model::broadcast::SourceHandlers,
	/// Closes when the route that minted the source goes, or `None` for a direct
	/// single-session broadcast with no announcing route.
	route: Option<kio::Consumer<()>>,
}

/// Serves the origin's track requests for one minted source until it closes: its
/// route goes, the peer stops selecting its identity, nothing holds it any more, or
/// the session dies. A closed source
/// takes no new tracks but lets those in flight run to their own end (moq-lite:
/// retraction does not disturb subscriptions already in flight); the session
/// dying drops them.
struct SourceServe {
	subscriber: Subscriber,
	path: Path,
	identity: Option<crate::Identity>,
	node: Option<crate::route::NodeName>,
	source: crate::model::broadcast::SourceGuard,
	dynamic: crate::broadcast::Requests,
	route: Option<kio::Consumer<()>>,
	// A dedicated close-watch handle, since each pending operation needs its own.
	closed: Transport,
	// Prove these nested tasks separately from the session's source task set.
	tracks: SendCell<kio::Tasks<TrackServeRun>>,
	/// Answers the datagram tracks consumers ask the source for.
	datagram_requests: crate::broadcast::DatagramRequests,
	datagrams: SendCell<kio::Tasks<DatagramServe>>,
	// The source ended: no more track requests will arrive.
	ended: bool,
	/// Answers listings of the source with the peer's TRACKS.
	lister: crate::broadcast::Lister,
	/// The peer's listing, while anyone lists the source.
	///
	/// Boxed: a poll takes it out while it runs, and most sources have none.
	listing: Option<Box<TracksRecv>>,
}

/// Forwards the peer's TRACKS listing of a source into the source's lister.
struct TracksRecv {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	session: Transport,
	stream: Option<Stream<Transport, Version>>,
	/// What the peer lists, by kind then name, each holding a `tracks` slot: discovery
	/// state the peer makes us hold.
	listed: TracksListed,
	synced: bool,
	/// Each event fans out to every reader, so a peer streaming add/remove churn must not
	/// hold the thread for as long as its bytes keep arriving.
	budget: kio::coop::Budget,
	/// A listing is a subscribe: it waits for a token that may cover the broadcast, and
	/// ends once the session stops allowing it.
	gate: crate::auth::Gate,
	/// Until the peer answers, what the source must still hold: the selected identity
	/// until the request is out, then no replacement, since a TRACKS request without an
	/// identity lists whichever one won the path when it arrived.
	unanswered: Option<crate::model::broadcast::RequestValidity>,
}

/// The tracks a peer lists, one map per kind since each kind is a namespace apart.
#[derive(Default)]
struct TracksListed {
	tracks: HashMap<Arc<str>, crate::session::Slot>,
	datagrams: HashMap<Arc<str>, crate::session::Slot>,
}

impl TracksListed {
	fn of(&mut self, kind: crate::broadcast::Kind) -> &mut HashMap<Arc<str>, crate::session::Slot> {
		match kind {
			crate::broadcast::Kind::Track => &mut self.tracks,
			crate::broadcast::Kind::Datagrams => &mut self.datagrams,
		}
	}

	/// The key listed for `name` of `kind`, shared rather than copied.
	fn known(&self, kind: crate::broadcast::Kind, name: &str) -> Option<Arc<str>> {
		let listed = match kind {
			crate::broadcast::Kind::Track => &self.tracks,
			crate::broadcast::Kind::Datagrams => &self.datagrams,
		};
		listed.get_key_value(name).map(|(name, _)| name.clone())
	}
}

/// A TRACKS event, with its name resolved against what the listing holds.
#[derive(Debug)]
enum Listing {
	Added(Arc<str>, lite::Listed),
	/// The listed name of that kind, or `None` if nothing of that kind and name is listed.
	Removed(crate::broadcast::Kind, Option<Arc<str>>),
	/// Like [`Self::Removed`].
	Finished(crate::broadcast::Kind, Option<Arc<str>>),
	Synced,
	Incomplete,
}

impl TracksRecv {
	/// Apply the peer's events until it ends the listing, or the error that ends it.
	fn poll(&mut self, source: &SourceServe, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match (&self.unanswered, &self.stream) {
			(Some(validity), None) => validity.check(waiter)?,
			(Some(validity), Some(_)) => validity.check_unanswered(waiter)?,
			(None, _) => {}
		}
		ready!(self.gate.poll_ready(waiter));
		if self.gate.poll_denied(waiter).is_ready() {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)));
		}
		let version = source.subscriber.version;
		let stream = match &mut self.stream {
			Some(stream) => stream,
			None => {
				let mut stream = ready!(Stream::poll_open(&self.session, &mut self.open, version, waiter))?;
				stream = stream.with_stats(source.subscriber.origin.stats());
				stream.writer.buffer(&lite::ControlType::Tracks)?;
				stream.writer.buffer(&lite::Tracks {
					broadcast: source.path.clone(),
					identity: source.identity.clone(),
					node: source.node,
				})?;
				self.stream.insert(stream)
			}
		};
		ready!(stream.writer.poll_flush(waiter))?;
		let resync = ready!(source.subscriber.peer_setup.poll_track_resync(waiter));
		loop {
			ready!(self.budget.poll_yield(waiter));
			// Resolved while the name is still the wire's: only a new listing copies it, and
			// a removal is a lookup.
			let listed = &self.listed;
			let event = ready!(stream.reader.poll_recv_with(waiter, |r| {
				Ok(match lite::TracksEvent::decode(r, version)? {
					lite::TracksEvent::Added { name, info } => Listing::Added(name.as_ref().into(), info),
					lite::TracksEvent::Removed { kind, name } => Listing::Removed(kind, listed.known(kind, &name)),
					lite::TracksEvent::Finished { kind, name } => Listing::Finished(kind, listed.known(kind, &name)),
					lite::TracksEvent::Synced => Listing::Synced,
					lite::TracksEvent::Incomplete => Listing::Incomplete,
				})
			}))
			.optional(&source.subscriber.session)?;
			self.unanswered = None;
			let Some(event) = event else {
				return Poll::Ready(Ok(()));
			};
			match event {
				Listing::Added(name, info) => {
					let listed = self.listed.of(info.kind());
					if listed.contains_key(&name) {
						return Poll::Ready(Err(protocol_violation(
							&source.subscriber.session,
							"duplicate TRACKS event",
						)));
					}
					let slot = source.subscriber.tracks.acquire()?;
					match info {
						lite::Listed::Track(info) => source.lister.add(name.clone(), crate::track::Info::from(info))?,
						lite::Listed::Datagrams(info) => source.lister.add(name.clone(), datagram::Info::from(info))?,
					}
					listed.insert(name, slot);
				}
				Listing::Removed(kind, name) => {
					let name =
						name.ok_or_else(|| protocol_violation(&source.subscriber.session, "unknown listed track"))?;
					self.listed.of(kind).remove(&name);
					source.lister.remove(kind, name)?;
				}
				Listing::Finished(kind, name) => {
					let name =
						name.ok_or_else(|| protocol_violation(&source.subscriber.session, "unknown listed track"))?;
					self.listed.of(kind).remove(&name);
					source.lister.finish(kind, name)?;
				}
				Listing::Incomplete => {
					if !resync || !self.synced {
						return Poll::Ready(Err(protocol_violation(
							&source.subscriber.session,
							"unexpected TRACKS_INCOMPLETE",
						)));
					}
					self.synced = false;
					source.lister.unsync();
				}
				Listing::Synced => {
					if std::mem::replace(&mut self.synced, true) {
						return Poll::Ready(Err(protocol_violation(
							&source.subscriber.session,
							"duplicate TRACKS event",
						)));
					}
					// Synced when the peer is, so a track listed after it is new upstream too.
					source.lister.synced();
				}
			}
		}
	}
}

impl SourceServe {
	fn gate(&self) -> crate::auth::Gate {
		if self.route.is_none() {
			crate::auth::Gate::direct(self.subscriber.auth.clone(), self.path.clone())
		} else {
			crate::auth::Gate::new(
				self.subscriber.auth.clone(),
				self.path.clone(),
				crate::auth::Direction::Subscribe,
			)
		}
	}

	fn new(mut subscriber: Subscriber, minted: MintedSource) -> Self {
		if subscriber.version.has_datagrams() && !subscriber.version.has_datagram_tracks() {
			subscriber.legacy_datagrams = Default::default();
		}
		let closed = subscriber.session.clone();
		Self {
			lister: minted.handlers.lister,
			listing: None,
			subscriber,
			path: minted.path,
			identity: minted.identity,
			node: minted.node,
			source: minted.source,
			datagram_requests: minted.handlers.datagrams,
			dynamic: minted.handlers.tracks,
			route: minted.route,
			closed,
			tracks: SendCell::default(),
			datagrams: SendCell::default(),
			ended: false,
		}
	}

	/// Answer the source's listings while anyone lists it, from the peer's TRACKS.
	fn poll_listing(&mut self, waiter: &kio::Waiter) {
		// Taken out while it runs, since it reads the rest of the source.
		let mut listing = self.listing.take();
		loop {
			match &mut listing {
				None => {
					if !matches!(self.lister.poll_wanted(waiter), Poll::Ready(Ok(()))) {
						break;
					}
					if !self.subscriber.version.has_tracks() {
						// An empty answer would claim the peer lists nothing.
						self.lister.abort(Error::Stream(crate::StreamError::NotSupported));
						continue;
					}
					listing = Some(Box::new(TracksRecv {
						open: Default::default(),
						session: self.subscriber.session.clone(),
						stream: None,
						listed: TracksListed::default(),
						synced: false,
						budget: kio::coop::Budget::new(32),
						gate: self.gate(),
						unanswered: Some(self.dynamic.validity().start()),
					}));
				}
				Some(_) if self.lister.poll_unwanted(waiter).is_ready() => {
					// Dropping the stream resets it.
					listing = None;
					self.lister.clear();
				}
				Some(recv) => match recv.poll(self, waiter) {
					Poll::Pending => break,
					// The peer's broadcast ended, whether or not its retraction has arrived:
					// end the listing and let go of what it listed.
					Poll::Ready(Ok(())) => {
						listing = None;
						self.lister.end();
					}
					Poll::Ready(Err(err)) => {
						tracing::debug!(broadcast = %self.path, %err, "tracks failed");
						if let Some(stream) = recv.stream.take() {
							stream.writer.abort(&err);
						}
						listing = None;
						self.lister.abort(err);
					}
				},
			}
		}
		self.listing = listing;
	}
}

impl kio::Task for SourceServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let _ = self.tracks.poll(waiter);
		let _ = self.datagrams.poll(waiter);
		// A batch of queued requests must not hold the thread from the session's other tasks.
		let mut budget = kio::coop::Budget::new(32);

		loop {
			if self.closed.poll_closed(waiter).is_ready() {
				// Session gone.
				return Poll::Ready(());
			}
			self.poll_listing(waiter);
			if self.ended {
				// Done once the tracks in flight are.
				ready!(self.datagrams.poll(waiter));
				return self.tracks.poll(waiter);
			}
			if let Poll::Ready(Ok(request)) = self.datagram_requests.poll_requested(waiter) {
				let serve = DatagramServe::new(
					self.gate(),
					self.subscriber.clone(),
					self.path.clone(),
					(self.identity.clone(), self.node),
					self.dynamic.validity().clone(),
					self.source.consume(),
					request,
				);
				self.datagrams.push(serve);
				ready!(budget.poll_yield(waiter));
				continue;
			}
			match self.dynamic.poll_requested_track(waiter) {
				Poll::Ready(Ok(request)) => {
					let serve = TrackServe {
						validity: self.dynamic.validity().clone(),
						route: self.route.clone(),
						source: Some((*self.source).clone()),
						subscriber: self.subscriber.clone(),
						path: self.path.clone(),
						identity: self.identity.clone(),
						node: self.node,
						name: request.name().to_string(),
						meta: request.meta(),
					};
					// One machine per track serves its lone subscription and any number
					// of fetches concurrently.
					self.tracks.push(TrackServeRun::new(serve, request));
					ready!(budget.poll_yield(waiter));
				}
				// The source was finished (unannounced) or aborted.
				Poll::Ready(Err(err)) => {
					tracing::debug!(%err, "source closed");
					self.ended = true;
				}
				Poll::Pending => {
					// The route that minted the source went: close it now.
					if self
						.route
						.as_ref()
						.is_some_and(|route| route.poll_closed(waiter).is_ready())
					{
						self.source.close();
						continue;
					}
					// Nothing holds the source and no track is on its way: retire it, so
					// what the session keeps for the path goes with the fronts that used
					// it, and a later request asks the route afresh. Declined when a holder
					// or a track got there first, so look again either way.
					if self.source.poll_unheld(waiter).is_pending() {
						break;
					}
					self.source.close_unheld();
				}
			}
		}

		// Newly requested tracks start now rather than on the next wake.
		let _ = self.tracks.poll(waiter);
		let _ = self.datagrams.poll(waiter);
		Poll::Pending
	}
}

/// Serves one datagram track a consumer asked a source for: subscribes to it upstream, and
/// keeps the subscriber priority current until nobody reads it or it ends. The session
/// routes its datagrams by Subscribe ID (see [`Subscriber::route_datagram`]).
///
/// Lite-07 asks on a Datagrams Stream. Lite-05/06 carry a name's stream track and datagram
/// track on one SUBSCRIBE, so this subscribes to the name's stream track through the source,
/// sharing its one upstream subscription with any stream reader, and takes the datagrams it
/// carries. Older versions carry no datagrams.
struct DatagramServe {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	subscriber: Subscriber,
	path: Path,
	identity: Option<crate::Identity>,
	node: Option<crate::route::NodeName>,
	validity: crate::model::broadcast::RequestValidity,
	// A dedicated close-watch handle.
	closed: Transport,
	id: u64,
	/// Lite-05/06: the source to subscribe to the stream track through, until it is asked.
	source: Option<crate::broadcast::Consumer>,
	state: DatagramState,
	/// Cancels the track once the session stops allowing its broadcast.
	gate: crate::auth::Gate,
	/// Holds the session busy while the track is subscribed.
	_working: crate::session::Working,
}

enum DatagramState {
	/// Asking the publisher: DATAGRAMS on lite-07, the stream track on lite-05/06.
	Open {
		request: datagram::Request,
	},
	/// Lite-07: waiting for DATAGRAMS_INFO.
	Info {
		request: datagram::Request,
		stream: Stream<Transport, Version>,
		/// The priority DATAGRAMS carried.
		priority: i8,
	},
	/// Lite-05/06: waiting for the stream track's subscription.
	Subscribe {
		request: datagram::Request,
		subscribing: track::Subscribing,
	},
	/// Lite-07: subscribed, forwarding priority changes until the track ends or nobody
	/// reads it.
	Live {
		producer: datagram::Producer,
		stream: Stream<Transport, Version>,
		priority: i8,
	},
	/// Lite-05/06: taking the stream track subscription's datagrams, with its priority,
	/// until the track ends or nobody reads them.
	Shared {
		producer: datagram::Producer,
		/// Boxed: far larger than the other states.
		subscriber: Box<track::Subscriber>,
		priority: i8,
	},
	/// The publisher ended the track: waiting for the end to apply, see
	/// [`Subscriber::end_datagrams`]. Lite-07 keeps its stream until then.
	Ending {
		applied: kio::Consumer<()>,
		writer: Option<crate::coding::Writer<crate::transport::boxed::SendStream, Version>>,
	},
	/// Our side finished: waiting for the publisher to read it.
	Finish {
		writer: crate::coding::Writer<crate::transport::boxed::SendStream, Version>,
	},
	Done,
}

impl DatagramServe {
	fn new(
		gate: crate::auth::Gate,
		subscriber: Subscriber,
		path: Path,
		(identity, node): (Option<crate::Identity>, Option<crate::route::NodeName>),
		validity: crate::model::broadcast::RequestValidity,
		source: crate::broadcast::Consumer,
		request: datagram::Request,
	) -> Self {
		let id = subscriber.next_id.fetch_add(1, atomic::Ordering::Relaxed);
		Self {
			open: Default::default(),
			gate,
			_working: subscriber.session.work().start(),
			closed: subscriber.session.clone(),
			subscriber,
			path,
			identity,
			node,
			validity,
			id,
			source: Some(source),
			state: DatagramState::Open { request },
		}
	}

	/// Route the track's datagrams to `producer` from now on.
	fn register(&self, producer: &datagram::Producer, timescale: Option<Timescale>) {
		self.subscriber.datagrams.lock().insert(
			self.id,
			DatagramEntry {
				producer: producer.clone(),
				timescale,
			},
		);
	}

	/// Lite-05/06: route the datagrams of the name's stream track subscription to `producer`.
	fn register_shared(&self, producer: &datagram::Producer, timescale: Option<Timescale>) {
		self.subscriber.legacy_datagrams.lock().insert(
			producer.name().to_string(),
			DatagramEntry {
				producer: producer.clone(),
				timescale,
			},
		);
	}

	/// Yield to the driver once the route is registered, so it routes the datagrams it held
	/// for this answer before the next pass may read the track's end, which removes the route.
	/// The answer, the first datagram and the end can share a receive pass.
	fn poll_routed(waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		waiter.waker().wake_by_ref();
		Poll::Pending
	}

	fn name(&self) -> &str {
		match &self.state {
			DatagramState::Open { request }
			| DatagramState::Info { request, .. }
			| DatagramState::Subscribe { request, .. } => request.name(),
			DatagramState::Live { producer, .. } | DatagramState::Shared { producer, .. } => producer.name(),
			DatagramState::Ending { .. } | DatagramState::Finish { .. } | DatagramState::Done => "",
		}
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let version = self.subscriber.version;
		loop {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err)));
			}
			if self.poll_unused(waiter).is_ready() {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)));
			}
			match &mut self.state {
				DatagramState::Open { request } => {
					self.validity.check(waiter)?;
					if !version.has_datagrams() || !version.has_track_stream() || self.closed.max_datagram_size() == 0 {
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}
					let priority = request.priority().unwrap_or_default();
					if !version.has_datagram_tracks() {
						let source = self.source.take().expect("asked once");
						let subscription = track::Subscription::default().prioritized(priority);
						let subscribing = source.track(request.name())?.subscribe(subscription).into_inner();
						let DatagramState::Open { request } = std::mem::replace(&mut self.state, DatagramState::Done)
						else {
							unreachable!()
						};
						self.state = DatagramState::Subscribe { request, subscribing };
						continue;
					}
					let mut stream = ready!(Stream::poll_open(
						&self.subscriber.session,
						&mut self.open,
						version,
						waiter
					))?
					.with_stats(self.subscriber.origin.stats());
					let DatagramState::Open { request } = std::mem::replace(&mut self.state, DatagramState::Done)
					else {
						unreachable!()
					};
					stream.writer.buffer(&lite::ControlType::Datagrams)?;
					stream.writer.buffer(&lite::Datagrams {
						id: self.id,
						broadcast: self.path.clone(),
						identity: self.identity.clone(),
						node: self.node,
						track: request.name().to_string().into(),
						priority,
					})?;
					self.state = DatagramState::Info {
						request,
						stream,
						priority,
					};
				}
				DatagramState::Info { stream, .. } => {
					self.validity.check_unanswered(waiter)?;
					ready!(stream.writer.poll_flush(waiter))?;
					let info = ready!(stream.reader.poll_recv::<lite::DatagramsInfo>(waiter))
						.required(&self.subscriber.session)?;
					let DatagramState::Info {
						request,
						stream,
						priority,
					} = std::mem::replace(&mut self.state, DatagramState::Done)
					else {
						unreachable!()
					};
					// A change since DATAGRAMS went out reaches the publisher as an update.
					let producer = request.accept(info.into());
					self.register(&producer, info.timescale);
					self.state = DatagramState::Live {
						producer,
						stream,
						priority,
					};
					return Self::poll_routed(waiter);
				}
				DatagramState::Subscribe { subscribing, .. } => {
					let subscriber = ready!(subscribing.poll_ok(waiter))?;
					let DatagramState::Subscribe { request, .. } =
						std::mem::replace(&mut self.state, DatagramState::Done)
					else {
						unreachable!()
					};
					let info = subscriber.info();
					let timescale = info.timescale;
					let priority = subscriber.subscription().policy().priority;
					let producer = request.accept(
						datagram::Info::default()
							.with_priority(info.priority)
							.with_timescale(timescale),
					);
					self.register_shared(&producer, timescale);
					// A change since the subscription went out reaches it on the next pass.
					self.state = DatagramState::Shared {
						producer,
						subscriber: Box::new(subscriber),
						priority,
					};
					return Self::poll_routed(waiter);
				}
				DatagramState::Live {
					producer,
					stream,
					priority,
				} => {
					// Nothing follows DATAGRAMS_INFO but the publisher's end.
					if let Poll::Ready(end) = stream.reader.poll_recv::<NoUpdate>(waiter) {
						let end = end.optional(&self.subscriber.session).map(|_| ());
						let DatagramState::Live { producer, stream, .. } =
							std::mem::replace(&mut self.state, DatagramState::Done)
						else {
							unreachable!()
						};
						if let Err(err) = end {
							self.subscriber.datagrams.lock().remove(&self.id);
							producer.abort(err.clone());
							return Poll::Ready(Err(err));
						}
						let mut ends = self.subscriber.datagram_ends.lock();
						ends.tracks.push((self.id, producer));
						self.state = DatagramState::Ending {
							applied: ends.applied.consume(),
							writer: Some(stream.writer),
						};
						continue;
					}
					if let Poll::Ready(next) = Self::poll_demand(producer, waiter, *priority) {
						*priority = next?;
						stream.writer.buffer(&lite::DatagramsUpdate { priority: *priority })?;
						continue;
					}
					ready!(stream.writer.poll_flush(waiter))?;
					return Poll::Pending;
				}
				DatagramState::Shared {
					producer,
					subscriber,
					priority,
				} => {
					// The stream track's end is the datagrams' end.
					if let Poll::Ready(end) = subscriber.poll_finished(waiter) {
						end?;
						let DatagramState::Shared { producer, .. } =
							std::mem::replace(&mut self.state, DatagramState::Done)
						else {
							unreachable!()
						};
						let key = self.subscriber.legacy_target(producer.name());
						let mut ends = self.subscriber.datagram_ends.lock();
						ends.shared.push((key, producer));
						self.state = DatagramState::Ending {
							applied: ends.applied.consume(),
							writer: None,
						};
						continue;
					}
					*priority = ready!(Self::poll_demand(producer, waiter, *priority))?;
					let subscription = subscriber.subscription().prioritized(*priority);
					subscriber.update(subscription)?;
				}
				DatagramState::Ending { applied, writer } => {
					ready!(applied.poll_closed(waiter));
					let Some(mut writer) = writer.take() else {
						return Poll::Ready(Ok(()));
					};
					if writer.finish().is_err() || !version.waits_for_subscriber_fin() {
						return Poll::Ready(Ok(()));
					}
					self.state = DatagramState::Finish { writer };
				}
				DatagramState::Finish { writer } => {
					let _ = ready!(writer.poll_close(waiter));
					return Poll::Ready(Ok(()));
				}
				DatagramState::Done => return Poll::Ready(Ok(())),
			}
		}
	}

	/// The subscriber priority once it differs from `sent`, or `Error::Stream(StreamError::Cancel)` once nobody
	/// reads the track. While only passive readers remain, the priority reads `None` but the
	/// track stays: park until demand returns or they leave.
	fn poll_demand(producer: &datagram::Producer, waiter: &kio::Waiter, sent: i8) -> Poll<Result<i8, Error>> {
		loop {
			match ready!(producer.poll_priority(waiter, Some(sent))) {
				Some(next) => return Poll::Ready(Ok(next)),
				// Atomic with a reader joining, whose priority the next pass reads.
				None if producer.close_unused() => return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
				None => {
					if producer.poll_priority(waiter, None).is_pending() && producer.poll_unused(waiter).is_pending() {
						return Poll::Pending;
					}
				}
			}
		}
	}

	/// Ready once nobody waits for the track during setup, which then ended it. Atomic with a
	/// joining reader: one that arrived meanwhile parks the poll on it leaving. Once
	/// subscribed, the serve watches its priority instead.
	fn poll_unused(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let closed = match &self.state {
				DatagramState::Open { request }
				| DatagramState::Info { request, .. }
				| DatagramState::Subscribe { request, .. } => {
					ready!(request.poll_unused(waiter));
					request.close_unused()
				}
				_ => return Poll::Pending,
			};
			if closed {
				return Poll::Ready(());
			}
		}
	}

	/// End the track and the request with `err`, unless it already ended. An ended track's
	/// route goes with its end instead, once the datagrams received with it routed: see
	/// [`Subscriber::end_datagrams`].
	fn abort(&mut self, err: Error) {
		match std::mem::replace(&mut self.state, DatagramState::Done) {
			DatagramState::Open { request } | DatagramState::Subscribe { request, .. } => request.reject(err),
			DatagramState::Info { request, stream, .. } => {
				stream.writer.abort(&err);
				request.reject(err);
			}
			DatagramState::Live { producer, stream, .. } => {
				self.subscriber.datagrams.lock().remove(&self.id);
				stream.writer.abort(&err);
				producer.abort(err);
			}
			DatagramState::Shared { producer, .. } => {
				self.subscriber.legacy_target(producer.name()).remove(&producer);
				producer.abort(err);
			}
			DatagramState::Ending { .. } | DatagramState::Finish { .. } | DatagramState::Done => {}
		}
	}
}

impl kio::Task for DatagramServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Checked before the auth wait too, so an abandoned request never parks on a token.
		if self.poll_unused(waiter).is_ready() {
			self.abort(Error::Stream(crate::StreamError::Cancel));
			return Poll::Ready(());
		}
		ready!(self.gate.poll_ready(waiter));
		// Nothing is left to revoke once the track ended, nor on a closed session, whose end
		// decides how the track ends.
		if !matches!(
			self.state,
			DatagramState::Ending { .. } | DatagramState::Finish { .. } | DatagramState::Done
		) && self.gate.poll_denied(waiter).is_ready()
			&& self.closed.poll_ending(waiter).is_pending()
		{
			tracing::info!(broadcast = %self.subscriber.log_path(&self.path), track = %self.name(), "datagrams no longer authorized");
			self.abort(Error::Stream(crate::StreamError::Unauthorized));
			return Poll::Ready(());
		}
		let err = match ready!(self.poll_serve(waiter)) {
			Ok(()) => return Poll::Ready(()),
			Err(err) => err,
		};
		tracing::debug!(id = self.id, broadcast = %self.subscriber.log_path(&self.path), track = %self.name(), %err, "datagrams ended");
		self.abort(err);
		Poll::Ready(())
	}
}
impl Drop for DatagramServe {
	fn drop(&mut self) {
		// Dropped with its source when the session dies.
		let err = self.subscriber.end_reason();
		self.abort(err);
	}
}

#[cfg(test)]
mod tests;

/// The ranges a SUBSCRIBE carries for `subscription`, each at its own priority and order,
/// without the empty ones.
///
/// A group ID is the group's start, so a time anchor goes out as the group ID it names,
/// on every version: a time start as the start, from the frame it resumes at (see
/// [`Subscription::resume`]), and a time end as the exclusive group past it, which lite-07
/// carries as the inclusive time again (see [`lite::Anchor::Absolute`]), or before the frame
/// it is capped at (see [`Subscription::cap`]). A placed live join goes out as
/// [`lite::Anchor::Joined`] from the frame it resumes at too, which only lite-07 carries: the
/// narrowing below makes it a time start first on an older wire.
/// `None` when nothing is left to ask for, which no wire can say. The caller narrows a
/// subscription for a wire without ranges to the one span it carries first (see
/// [`wire_span`]).
///
/// A wire without ranges reads a start as the first group at or after it, so a time start
/// between two groups misses the one containing it there.
fn wire_ranges(subscription: &Subscription, ranged: bool) -> Option<Vec<lite::Range>> {
	let mut ranges = Vec::with_capacity(subscription.ranges.len());
	// A switch resumes the group it starts at past the frames the readers hold.
	let resumed = |group| match subscription.resume {
		Some(resume) if resume.group == group => resume,
		_ => Position::group(group),
	};
	for (index, range) in (0..).zip(&subscription.ranges) {
		if range.is_empty() {
			continue;
		}
		// One from the oldest group goes upstream with no start, for the max age to place there,
		// and a live join as itself, for the upstream to place behind its own live edge, or
		// where it was already placed.
		let start = match (range.start, subscription.placed.get(&index)) {
			(track::Start::Live { max, .. }, Some(group)) => Some(lite::Anchor::Joined {
				at: resumed(*group),
				max,
			}),
			(track::Start::Oldest, _) => None,
			(track::Start::Live { min, max }, None) => Some(lite::Anchor::Live { min, max }),
			// Exact group placement (Position) or pre-lite-07 wire (which has no Time anchor).
			(track::Start::Time(_), Some(group)) => Some(lite::Anchor::Absolute(resumed(*group))),
			(track::Start::Time(time), None) if !ranged => Some(lite::Anchor::Absolute(resumed(time))),
			// Lite-07 Time anchor: containment lookup, unless resuming mid-group at that exact start.
			(track::Start::Time(time), None) => match subscription.resume {
				Some(resume) if resume.group == time && resume.frame != 0 => Some(lite::Anchor::Absolute(resume)),
				_ => Some(lite::Anchor::Time(time)),
			},
		};
		// A switch caps the copy it replaces where the new one resumes, before a frame of the
		// group it ends at.
		let end = range.end.and_then(|time| match subscription.cap {
			Some(cap) if cap.group == time && cap.frame != 0 => Some(lite::Anchor::Absolute(cap)),
			_ if ranged => (time < u64::MAX).then_some(lite::Anchor::Time(time)),
			_ => Some(lite::Anchor::Absolute(Position::group(time.checked_add(1)?))),
		});
		ranges.push(lite::Range {
			start,
			end,
			priority: range.priority,
			order: range.order,
		});
	}
	(!ranges.is_empty()).then_some(ranges)
}

/// `subscription` narrowed to the one span a wire without ranges carries, which the
/// subscribers' own reads narrow again.
///
/// It starts at the lowest start. A subscription with only ranges without a start asks with
/// none, which a pre-06 publisher reads as the latest group and a lite-06 one as no floor,
/// under the widest max age among them, the one `Subscriber Max Age` the wire carries: a
/// live join with no lag limit (see [`track::Start::within`]), or none while a
/// range from the oldest group asks for history. One mixing the two asks from group 0,
/// history, since no single start covers both: the latest group may sit below the start.
///
/// It ends at a group's end, never at a Position: a publisher without ranges caps its cursor
/// there and FINs the group, which would read as the group finishing short. A copy a switch
/// replaces sends its boundary group whole there instead (see [`Subscription::cap`]).
fn wire_span(mut subscription: Subscription) -> Subscription {
	subscription.cap = None;
	let start = match subscription.start() {
		Some(start) => Some(start),
		None if subscription.times().any(|(_, time)| time.is_some()) => Some(0),
		None => None,
	};
	let max = subscription.max_age();
	let mut span = subscription.with_start(start);
	for range in &mut span.ranges {
		if let (track::Start::Oldest, Some(max)) = (range.start, max) {
			range.start = track::Start::within(max);
		}
	}
	span
}

/// The at-most-one live upstream subscription: its control stream plus the params
/// echoed in every SUBSCRIBE_UPDATE.
struct SubStream {
	stream: Stream<Transport, Version>,
	id: u64,
	/// The `Subscriber Max Age` a wire before lite-07 carries, echoed in every
	/// SUBSCRIBE_UPDATE; refreshed as the downstream aggregate changes.
	max_delay: Option<Duration>,
	/// A legacy DROP can cross an update, so only the narrowest finite max ever asked is safe.
	drop_budget: Option<Duration>,
	/// The exclusive group end every live range the SUBSCRIBE and each SUBSCRIBE_UPDATE asked
	/// ended at, `None` once one followed the live edge or two ended apart: the cap a
	/// stale drop is recorded within, so a reader capped alike settles on it. The wire does not
	/// say which update a drop crossed, so a cap that ever varied settles no capped reader.
	stale_cap: Option<u64>,
	/// The lowest absolute start among the ranges, or `None` when one counts back from
	/// the latest group: the floor below which nothing is asked for.
	start: Option<u64>,
	/// The ranges on the wire by Range ID, never empty: the demand's, its probes, then the
	/// fills'.
	live: lite::LiveRanges,
	/// The demand the ranges ask for, `None` when they ask only for fills.
	demand: Option<Subscription>,
	/// The Range IDs of the fills' ranges; the rest are the demand's, which alone set where
	/// the live feed is. Held by ID, since a fill may ask for exactly what a demand range does,
	/// and until SUBSCRIBE_START even once retired, since it answers every range the
	/// SUBSCRIBE carried.
	fill_ids: std::collections::BTreeSet<u64>,
	/// The Range IDs of the probes: a range of its own from each time start the copy's readers
	/// wait on (see [`Subscription::asks`]), asking only where the publisher starts it, and
	/// one for each live join they wait on that no unanswered range asks (see
	/// [`Subscription::joins`]). Like a fill's, it says nothing of where the live feed is. Held
	/// until SUBSCRIBE_START even once retired, as [`Self::fill_ids`] is.
	probe_ids: std::collections::BTreeSet<u64>,
	/// The groups the ranges ask for fills.
	fill_groups: rangemap::RangeSet<u64>,
	priority: i8,
	order: crate::track::Order,
	/// The start the SUBSCRIBE itself carried, fixed for the stream's life. A
	/// SUBSCRIBE_START describes this demand and no fresh one follows an update,
	/// so a buffered START only applies while `start` still equals it: while the
	/// start sits elsewhere the request-tracked floor stands instead, and demand
	/// returning here makes the declaration valid again.
	requested: Option<u64>,
	/// The groups received for this subscription, shared with its [`TrackEntry`].
	tail: kio::Producer<Tail>,
	/// The first group the publisher serves, once SUBSCRIBE_START says: `Some(None)` when it
	/// starts no range.
	started: Option<Option<u64>>,
	/// Whether a lite-07 SUBSCRIBE_START took the copy live: later ones only move its edge.
	went_live: bool,
	/// The tail of a lite-07 subscription whose publisher sent SUBSCRIBE_END: once it
	/// settles the copy finishes and FINs, while demand and responses keep flowing meanwhile.
	finishing: Option<Settle>,
	/// A pipelined subscription's group streams stay parked until the responses that beat the
	/// accept are read, as they would have been without the wait: a SUBSCRIBE_START says where
	/// the feed starts before its first group does.
	parked: bool,
	/// Where each live range's SUBSCRIBE_START says its delivery starts, by
	/// Range ID, `None` for one with nothing to deliver.
	starts: std::collections::BTreeMap<u64, Option<u64>>,
	/// The tick the copy recorded each live join range's answer at, by Range ID (see
	/// [`track::Producer::answer_join`]): one with none is still unanswered.
	join_ticks: std::collections::BTreeMap<u64, u64>,
	/// The narrowest max age each live join range was asked under up to its answer, or each
	/// placed one ever, by Range ID, beside the one it asks now: a relay answering it starts no lower
	/// than the groups its own copy's max age bound expired, a bound that max may have set, so the
	/// answer places only readers within it.
	join_budgets: std::collections::BTreeMap<u64, Duration>,
	/// What [`Self::declare`] last declared on the copy, so an unchanged one is not declared
	/// again: each declaration restarts the grace of the gaps above it.
	declared: Option<(Option<u64>, bool)>,
	/// The track's exclusive end (SUBSCRIBE_END), once declared.
	end: Option<lite::SubscribeEnd>,
	/// The refresh join's wanted group, restated in every SUBSCRIBE_UPDATE.
	wanted: Option<u64>,
	/// A newer wanted group held until the live joins out when it was first seen are answered.
	held: Option<HeldRefresh>,
	/// Whether [`Self::fed`] may have changed since the last [`track::Producer::set_fed`].
	fed_dirty: bool,
	/// Until the publisher's first response, what the source must still hold: a SUBSCRIBE
	/// without an identity resolves whichever one wins the path when it arrives, so one
	/// still unanswered once another identity takes the path may be answered by it.
	unanswered: Option<crate::model::broadcast::RequestValidity>,
	/// Holds the session busy for as long as the subscription is open.
	_working: crate::session::Working,
}

/// A refresh request a relay holds back: the wanted group it asks for, and the Range ID next
/// assigned once the update that saw it was edited, below which every live join answers first.
#[derive(Clone, Copy)]
struct HeldRefresh {
	wanted: u64,
	before: u64,
}

impl SubStream {
	/// Whether a lite-07 publisher still owes SUBSCRIBE_START once it ended the track: it
	/// answers even when no group resolved the start, unless nothing was asked below the end.
	fn awaits_start(&self) -> bool {
		self.started.is_none() && self.end.as_ref().is_some_and(|end| end.group > self.start.unwrap_or(0))
	}

	/// Lite-07's declaration of where the live feed starts: the lowest start the demand's live
	/// ranges report, or the requested floor, pending, while SUBSCRIBE_START or a range's
	/// SUBSCRIBE_START has yet to say where one starts. A range added once the feed started
	/// leaves it standing while it can't start below it (see [`starts_past`]). `None` before
	/// lite-07, whose one start describes only the SUBSCRIBE's demand, and while the ranges ask
	/// only for fills.
	fn feed_start(&self) -> Option<(Option<u64>, bool)> {
		if !self.live.reports_starts() || self.demand.is_none() {
			return None;
		}
		let feeding = || self.live.iter().filter(|(id, _)| self.feeds(*id));
		let mut start: Option<u64> = None;
		let mut unanswered = false;
		for (id, _) in feeding() {
			match self.starts.get(&id) {
				// A range with no group there serves nothing to start from.
				Some(Some(at)) => start = Some(start.map_or(*at, |start| start.min(*at))),
				Some(None) => {}
				None => unanswered = true,
			}
		}
		let lower = |range: &lite::Range| match (self.started, start) {
			(Some(_), Some(start)) => !starts_past(range, start),
			_ => true,
		};
		if unanswered && feeding().any(|(id, range)| !self.starts.contains_key(&id) && lower(range)) {
			return Some((self.start, true));
		}
		Some((start, self.started.is_none()))
	}

	/// Tell the copy where the publisher started each live range: one asked from a group, or
	/// from the oldest group as time 0, which a reader's time start there resolves to when the
	/// copy can't place it among its groups; and one asked as a live join, whose answer alone
	/// places that join for the copy's readers, whatever max age each asks.
	/// Lite-07 only, where each range's start is reported.
	fn report_starts(&mut self, serving: &track::Producer) {
		if !self.live.reports_starts() {
			return;
		}
		let mut times = Vec::new();
		for (id, range) in self.live.iter() {
			let Some(&start) = self.starts.get(&id) else {
				continue;
			};
			let asked = match range.start {
				Some(lite::Anchor::Time(time)) => time,
				// A max age, now or under a retune since, may start it past groups the publisher
				// still holds, as stale for this join alone, so its answer proves nothing of history.
				// Its readers are placed already.
				Some(lite::Anchor::Joined { at, max }) => {
					let asked = self.join_budgets.get(&id).copied().unwrap_or(Duration::MAX);
					if asked.min(crate::track::budget(max)) < Duration::MAX {
						continue;
					}
					at.group
				}
				None => 0,
				Some(lite::Anchor::Live { min, max }) => {
					// Recorded once, as it arrives: a reader that began waiting since takes only a
					// newer answer.
					if let std::collections::btree_map::Entry::Vacant(entry) = self.join_ticks.entry(id) {
						let asked = self.join_budgets.get(&id).copied().unwrap_or(Duration::MAX);
						let budget = asked.min(crate::track::budget(max));
						// Kept with it, so a retune wider after it lands still finds the answer narrower.
						self.join_budgets.insert(id, budget);
						entry.insert(serving.answer_join(id, min, through(range.end), start, budget));
					}
					continue;
				}
				// Position (Absolute) matches the exact group only, never proving time containment.
				Some(lite::Anchor::Absolute(_)) => continue,
			};
			// Whether a range with no group to deliver says its publisher held none at or before
			// its reach: only one whose end takes in the group containing its time, which a
			// range that ends before its time may not, and an open one always does.
			let reaches = match range.end {
				Some(lite::Anchor::Absolute(end)) if end.frame == 0 => end.group > asked,
				Some(lite::Anchor::Absolute(end)) => end.group >= asked,
				Some(lite::Anchor::Time(end)) => end >= asked,
				Some(lite::Anchor::Live { .. } | lite::Anchor::Joined { .. }) => false,
				None => true,
			};
			// One with no group to deliver says nothing of its time unless it reaches it.
			if start.is_some() || reaches {
				times.push((asked, start));
			}
		}
		serving.time_starts(times);
		let live = &self.live;
		serving.retain_joins(|id, min, end| live.get(id).is_some_and(|range| wire_join(range) == Some((min, end))));
	}

	/// Declare on the copy where the live feed starts, by [`Self::feed_start`], so a reader
	/// waiting on each group in key starts there rather than at whatever arrives first.
	fn declare(&mut self, serving: &mut track::Producer) {
		let Some(next) = self.feed_start() else {
			return;
		};
		if self.declared.replace(next) == Some(next) {
			return;
		}
		let _ = match next {
			(start, true) => serving.request_start(start),
			(Some(start), false) => serving.start_resolved(start),
			(None, false) => serving.start_at(None),
		};
	}

	/// `largest`, when this bounded subscription's ranges, as SUBSCRIBE_START resolved them,
	/// stop short of it, so the feed never delivers it. The range and arrival ledger then wait
	/// for the groups it owes instead of an edge outside the requested history. A feed that
	/// serves Largest waits for it, so an old cache is judged against that edge. A range still
	/// unanswered is not waited on: going live is decided once, and it may yet answer with no
	/// group, which would leave the wait unreleased, while the recorded Largest still bounds reads.
	fn never_serves(&self, largest: Option<Position>) -> Option<Position> {
		largest.filter(|largest| {
			self.live.iter().all(|(_, range)| range.end.is_some())
				&& self
					.spans()
					.is_none_or(|spans| !spans.iter().any(|span| span.contains(&largest.group)))
		})
	}

	/// Where the live range `id` delivers from, `None` while nothing says yet, and `Some(None)`
	/// for a range with no group to deliver.
	///
	/// Lite-07 reports every range's start: SUBSCRIBE_START the SUBSCRIBE's, and
	/// SUBSCRIBE_START each one an update added. Before it, the one start describes the
	/// SUBSCRIBE's range, so a range an update replaced it with delivers from its absolute
	/// start, or else from where delivery started.
	fn range_start(&self, id: u64, range: &lite::Range) -> Option<Option<u64>> {
		if let Some(start) = self.starts.get(&id) {
			return Some(*start);
		}
		if self.live.reports_starts() {
			return None;
		}
		match range.start {
			Some(lite::Anchor::Absolute(start)) => Some(Some(start.group)),
			Some(lite::Anchor::Time(time)) => Some(Some(time)),
			_ => self.started.flatten().or(self.start).map(Some),
		}
	}

	/// Where each bounded range delivers, as its reported start resolved it, up to its end.
	/// `None` when a range is open, or nothing says yet where one starts.
	fn spans(&self) -> Option<Vec<std::ops::Range<u64>>> {
		self.live
			.iter()
			.map(|(id, range)| {
				range.end?;
				let end = through(range.end).map_or(0, |last| last.saturating_add(1));
				// Each range's own start accounts for its skipped prefix.
				let start = self.range_start(id, range)?.unwrap_or(end);
				Some(start..end)
			})
			.collect()
	}

	/// The groups the publisher still owes once it has ended the subscription, one run per
	/// range: the publisher accounts for nothing between disjoint ranges.
	///
	/// `None` when nothing says which: drafts before SUBSCRIBE_END only have the FIN, and a
	/// lite-07 range an update added owes nothing known until SUBSCRIBE_START says where it
	/// starts. Without a SUBSCRIBE_START the publisher served no group at all. Each range is
	/// owed from its reported start (see [`Self::range_start`]), which accounts for a skipped
	/// prefix and resolves a relative or time start. A prefix can still be owed by another range.
	///
	/// Before lite-07 nothing answers an update, and the publisher applies none once it has
	/// sent its FIN, so a floor an update lowered may never have reached it: nothing below where
	/// SUBSCRIBE_START served from is owed. One that arrives before the tail settles is still
	/// delivered.
	fn owed(&self, requested_end: Option<u64>) -> Option<Vec<std::ops::Range<u64>>> {
		let end = self.end.as_ref()?.group;
		let end = requested_end.map_or(end, |requested| requested.min(end));
		if self.started.is_none() {
			return Some(Vec::new());
		}
		let answered = match self.live.reports_starts() {
			true => None,
			false => self.started.flatten(),
		};
		let mut owed = Vec::new();
		for (id, range) in self.live.iter() {
			let Some(start) = self.range_start(id, range)? else {
				continue;
			};
			let start = answered.map_or(start, |answered| start.max(answered));
			let stop = match range.end {
				Some(_) => through(range.end).map_or(0, |last| last.saturating_add(1)).min(end),
				None => end,
			};
			if start < stop {
				owed.push(start..stop);
			}
		}
		Some(owed)
	}

	/// The groups the demand's ranges feed the copy, each from where it delivers, or from the
	/// oldest while nothing says yet, so a read of history waits for the feed rather than ask
	/// a fill for a group it may still deliver. An absolute floor feeds from itself: a group
	/// created below the first served one still arrives.
	fn fed(&self) -> track::Fed {
		let mut groups = rangemap::RangeSet::new();
		for (id, range) in self.live.iter().filter(|(id, _)| self.feeds(*id)) {
			let start = match range.start {
				Some(lite::Anchor::Absolute(start)) => start.group,
				_ => match self.range_start(id, range).unwrap_or(Some(0)) {
					Some(start) => start,
					None => continue,
				},
			};
			let end = match range.end {
				None => u64::MAX,
				Some(_) => through(range.end).map_or(0, |last| last.saturating_add(1)),
			};
			if start < end {
				groups.insert(start..end);
			}
		}
		track::Fed::Groups(groups)
	}

	/// The groups the live range `id` asks for a fill, `None` for one of the demand's.
	fn fill_range(&self, id: u64) -> Option<std::ops::Range<u64>> {
		if !self.fill_ids.contains(&id) {
			return None;
		}
		let range = self.live.get(id)?;
		match (range.start, range.end) {
			(Some(lite::Anchor::Absolute(start)), Some(lite::Anchor::Absolute(end))) => {
				let stop = match end.frame {
					0 => end.group,
					_ => end.group.saturating_add(1),
				};
				Some(start.group..stop)
			}
			_ => None,
		}
	}

	/// Whether a live join with a Range ID below `before` still awaits its SUBSCRIBE_START. A
	/// refresh asked meanwhile can land its fresh group here ahead of that answer, superseding
	/// the cached group the joiner is owed first. A join already placed needs no answer.
	fn joining(&self, before: u64) -> bool {
		self.live.reports_starts()
			&& self.live.iter().any(|(id, range)| {
				id < before && matches!(range.start, Some(lite::Anchor::Live { .. })) && !self.starts.contains_key(&id)
			})
	}

	/// Whether the live range `id` is the demand's, which alone says where the live feed is:
	/// neither a fill's nor a probe.
	fn feeds(&self, id: u64) -> bool {
		!self.fill_ids.contains(&id) && !self.probe_ids.contains(&id)
	}

	/// Readers switch routes independently. A reader draining the old route places its
	/// join and caps it, but until the last reader switches the same live range can
	/// still cover it. Only an upstream answer proves where that live range starts.
	fn coalesce_joins(&self, ranges: &mut Vec<lite::Range>) {
		if ranges.len() < 2
			|| !ranges
				.iter()
				.any(|range| matches!(range.start, Some(lite::Anchor::Joined { .. })))
		{
			return;
		}
		let wanted: std::collections::HashSet<_> = ranges.iter().copied().collect();
		let mut covered = std::collections::HashSet::new();
		for (id, range) in self.live.iter() {
			if let Some(lite::Anchor::Live { max, .. }) = range.start
				&& range.end.is_none()
				&& self.feeds(id)
				&& wanted.contains(range)
				&& let Some(&Some(group)) = self.starts.get(&id)
				&& self
					.join_budgets
					.get(&id)
					.is_none_or(|asked| *asked >= track::budget(max))
			{
				covered.insert(lite::Range {
					start: Some(lite::Anchor::Joined {
						at: Position::group(group),
						max,
					}),
					..*range
				});
			}
		}
		ranges.retain(|range| !covered.contains(&lite::Range { end: None, ..*range }));
	}

	/// Edit the live ranges into `ranges`, the demand's then `probes` probes, then the last
	/// `fills` of which are the held fills', forgetting the starts of those retired. A fill or
	/// probe asking for what a demand range does still takes a range of its own, so each Range
	/// ID stays the demand's, a probe, or a fill's. A live join asked under another max age
	/// alone is retuned in place, keeping its answer, and an unanswered one remembers the
	/// narrowest it was asked under. Returns the edit, and whether it changed the demand's or
	/// the fills' ranges.
	///
	/// `reasked` retires each of those live probes and adds it afresh: a live join answered
	/// before a reader began waiting on it.
	fn edit(
		&mut self,
		ranges: &[lite::Range],
		(probes, fills): (usize, usize),
		reasked: &std::collections::BTreeSet<u64>,
	) -> Result<(lite::RangeEdit, bool), Error> {
		let before: Vec<_> = self
			.live
			.iter()
			.map(|(id, _)| id)
			.filter(|id| !self.probe_ids.contains(id))
			.collect();
		let demand = ranges.len().saturating_sub(fills).saturating_sub(probes);
		let kind = |index: usize| match index {
			index if index < demand => Kind::Demand,
			index if index < demand + probes => Kind::Probe,
			_ => Kind::Fill,
		};
		// Keyed by kind, and whether it is a range to ask afresh, which nothing wanted matches.
		let keyed: Vec<_> = ranges
			.iter()
			.enumerate()
			.map(|(index, range)| ((kind(index), false), *range))
			.collect();
		let stale = reasked;
		let (fill_ids, probe_ids) = (&self.fill_ids, &self.probe_ids);
		let kind_of = |id: u64| match (fill_ids.contains(&id), probe_ids.contains(&id)) {
			(true, _) => Kind::Fill,
			(_, true) => Kind::Probe,
			_ => Kind::Demand,
		};
		// Before a retune moves it: the publisher may answer under the max age asked until then.
		for (id, range) in self.live.iter() {
			let unanswered = match range.start {
				Some(lite::Anchor::Live { max, .. }) if !self.join_ticks.contains_key(&id) => Some(max),
				// Every max a placed join was ever asked under, answered or not: a retune keeps its
				// answer, which proves history only if none was finite.
				Some(lite::Anchor::Joined { max, .. }) => Some(max),
				_ => None,
			};
			if let Some(max) = unanswered {
				let asked = self.join_budgets.entry(id).or_insert(Duration::MAX);
				*asked = (*asked).min(crate::track::budget(max));
			}
		}
		let (edit, added) = self.live.edit_keyed(&keyed, |id| (kind_of(id), stale.contains(&id)))?;
		let live = &self.live;
		self.starts.retain(|id, _| live.get(*id).is_some());
		self.join_ticks.retain(|id, _| live.get(*id).is_some());
		self.join_budgets.retain(|id, _| live.get(*id).is_some());
		if self.started.is_some() {
			self.fill_ids.retain(|id| live.get(*id).is_some());
			self.probe_ids.retain(|id| live.get(*id).is_some());
		}
		if cap_of(&self.live) != self.stale_cap {
			self.stale_cap = None;
		}
		for (id, (kind, _)) in added {
			match kind {
				Kind::Fill => _ = self.fill_ids.insert(id),
				Kind::Probe => _ = self.probe_ids.insert(id),
				Kind::Demand => {}
			}
		}
		let changed = !(self.live.iter().map(|(id, _)| id))
			.filter(|id| !self.probe_ids.contains(id))
			.eq(before);
		self.fed_dirty = true;
		Ok((edit, changed))
	}
}

/// Whether the live range `range`, once answered, starts at or past group `start`, which the
/// live feed already serves: from a time at or past it, as the group containing that time is,
/// from a join placed there, or at the latest group, which no group the feed serves is past.
fn starts_past(range: &lite::Range, start: u64) -> bool {
	match range.start {
		Some(lite::Anchor::Absolute(at) | lite::Anchor::Joined { at, .. }) => at.group >= start,
		Some(lite::Anchor::Time(time)) => time >= start,
		Some(lite::Anchor::Live { min, .. }) => min == Some(Duration::ZERO),
		None => false,
	}
}

/// The probes to ask for `asks` and `joins` beside the demand's `ranges` (see [`probes`] and
/// [`join_probes`]), and the live probes to ask afresh. A time start's and a join's in turn,
/// then whichever kind is left, so a flood of either leaves the other its share of what fits.
fn wanted_probes(
	active: Option<&SubStream>,
	asks: &[u64],
	joins: &[track::JoinAsk],
	ranges: &[lite::Range],
) -> (Vec<lite::Range>, std::collections::BTreeSet<u64>) {
	let times = probes(asks, ranges);
	let (joined, reasked) = join_probes(active, joins, ranges);
	let mut wanted = Vec::with_capacity(times.len() + joined.len());
	let (mut times, mut joined) = (times.into_iter(), joined.into_iter());
	loop {
		match (times.next(), joined.next()) {
			(None, None) => break,
			(time, join) => wanted.extend(time.into_iter().chain(join)),
		}
	}
	(wanted, reasked)
}

/// The probes to ask for `asks`, each a time start the copy's readers wait on, beside the
/// demand's `ranges`: a demand range from the same time answers it already.
fn probes(asks: &[u64], ranges: &[lite::Range]) -> Vec<lite::Range> {
	if asks.is_empty() {
		return Vec::new();
	}
	let answered: std::collections::HashSet<u64> = (ranges.iter())
		.filter_map(|range| match range.start {
			Some(lite::Anchor::Time(time)) => Some(time),
			_ => None,
		})
		.collect();
	(asks.iter())
		.filter(|time| !answered.contains(time))
		.map(|&time| probe(time))
		.collect()
}

/// The probes to ask for `joins`, each a live join the copy's readers wait on, beside the
/// demand's `ranges` on `active`, and the live probes to ask afresh: one answered before a
/// reader began waiting.
///
/// A live range asking the join answers it when it is still unanswered, or was answered after
/// every waiting reader began, under a max age as wide as theirs. So does a demand range asking
/// it that this edit adds, which its answer comes after. A probe answering it stays until its
/// readers stop waiting, so its answer outlives their placing, and asks the widest max age they
/// wait with, retuned in place as that moves.
fn join_probes(
	active: Option<&SubStream>,
	joins: &[track::JoinAsk],
	ranges: &[lite::Range],
) -> (Vec<lite::Range>, std::collections::BTreeSet<u64>) {
	let mut probes = Vec::new();
	let mut reasked = std::collections::BTreeSet::new();
	for join in joins {
		let key = Some((join.min, join.end));
		// Each live range asking the join, with whether it is a probe and whether it answers:
		// answered after every waiting reader began, or still to answer, under a max age as wide
		// as theirs, now and before any retune since: the publisher may answer under the max asked
		// until then.
		let answers = |id: u64| {
			let Some(active) = active else {
				return false;
			};
			let asked = active.join_budgets.get(&id).copied().unwrap_or(Duration::MAX);
			let now = match active.live.get(id).and_then(|range| range.start) {
				Some(lite::Anchor::Live { max, .. }) => crate::track::budget(max),
				_ => Duration::ZERO,
			};
			let wide = asked.min(now) >= join.budget;
			match active.join_ticks.get(&id) {
				Some(tick) => *tick > join.since && wide,
				None => !active.starts.contains_key(&id) && wide,
			}
		};
		let live: Vec<(u64, bool)> = active
			.into_iter()
			.flat_map(|active| {
				(active.live.iter())
					.filter(|(id, range)| wire_join(range) == key && !active.fill_ids.contains(id))
					.map(|(id, _)| (id, active.probe_ids.contains(&id)))
			})
			.collect();
		// A demand range answers only while this edit keeps it: one the going-out ranges no longer
		// ask, hidden by a wider range or collapsed into another, is retired with its answer.
		let kept = ranges.iter().any(|range| wire_join(range) == key);
		let demand_answers = kept && live.iter().any(|&(id, probe)| !probe && answers(id));
		let added = kept && !live.iter().any(|&(_, probe)| !probe);
		if demand_answers || added {
			continue;
		}
		let probing: Vec<u64> = live.iter().filter(|(_, probe)| *probe).map(|(id, _)| *id).collect();
		if !probing.iter().any(|&id| answers(id)) {
			reasked.extend(probing);
		}
		probes.push(join_probe(join));
	}
	(probes, reasked)
}

/// The live probes in `reasked` whose join a fresh probe among `probes` still asks, so each is
/// retired and asked afresh; the rest stay, as no probe that fit replaces them. Matched by the
/// join each asks, not the whole range: the fresh probe asks the max its readers now wait
/// with, which may differ from the one the live probe was answered under.
fn fitted_reasks(
	active: Option<&SubStream>,
	reasked: std::collections::BTreeSet<u64>,
	probes: &[lite::Range],
) -> std::collections::BTreeSet<u64> {
	if reasked.is_empty() {
		return reasked;
	}
	let kept: std::collections::HashSet<_> = probes.iter().filter_map(wire_join).collect();
	(reasked.into_iter())
		.filter(|id| {
			(active.and_then(|active| active.live.get(*id)))
				.and_then(wire_join)
				.is_some_and(|join| kept.contains(&join))
		})
		.collect()
}

/// The range a copy asks its upstream to place the live join `join` with: the join itself,
/// under the widest max age its readers wait with, so readers waiting on it share it, as a
/// demand range asking it goes out (see [`wire_ranges`]).
fn join_probe(join: &track::JoinAsk) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::Live {
			min: join.min,
			max: join.max(),
		}),
		end: join.end.map(lite::Anchor::Time),
		..lite::Range::OPEN
	}
}

/// The live join a wire range asks, as its lag and inclusive end (see [`through`]), `None`
/// for one that isn't a live join. Where it lands doesn't depend on its max age.
fn wire_join(range: &lite::Range) -> Option<(Option<Duration>, Option<u64>)> {
	match range.start {
		Some(lite::Anchor::Live { min, .. }) => Some((min, through(range.end))),
		_ => None,
	}
}

/// Why a lite-07 subscription whose tail lost the proof for what it owes gives its track back:
/// only this subscription forgot, so the same route may still serve the rest on a fresh one, and
/// the session stays up. Not `Unroutable`, which would leave the readers waiting for a route
/// change that a relay with one route never sees.
fn lost_proof(serve: &TrackServe) -> Error {
	tracing::warn!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "subscription tail forgot runs it still owes");
	Error::Stream(crate::StreamError::Cancel)
}

/// The narrowest max age among the live joins of `live`, `Duration::MAX` for none: the budget
/// an upstream may judge a group too old under, which a stream reset as too old names nowhere.
fn narrowest(live: &lite::LiveRanges) -> Duration {
	(live.iter())
		.filter_map(|(_, range)| match range.start {
			Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => {
				Some(max.unwrap_or(Duration::MAX))
			}
			_ => None,
		})
		.min()
		.unwrap_or(Duration::MAX)
}

/// The exclusive group end past every range among `live`, `None` when one follows the live
/// edge: the cap a stale drop is judged within.
fn cap_of(live: &lite::LiveRanges) -> Option<u64> {
	let mut cap = None;
	for (_, range) in live.iter() {
		range.end?;
		// A range ending before the first group reaches none.
		let reach = through(range.end).map_or(0, |last| last.saturating_add(1));
		cap = Some(cap.unwrap_or(0).max(reach));
	}
	cap
}

/// The last time a live range reaches, as its own inclusive time: an exclusive group end stops
/// at the time before it. `None` for one following the live edge.
fn through(end: Option<lite::Anchor>) -> Option<u64> {
	match end? {
		lite::Anchor::Absolute(end) if end.frame == 0 => end.group.checked_sub(1),
		lite::Anchor::Absolute(end) => Some(end.group),
		lite::Anchor::Time(end) => Some(end),
		lite::Anchor::Live { .. } | lite::Anchor::Joined { .. } => None,
	}
}

/// The newer of two answers' edges: a Largest over none, the later of two. Two naming the same
/// position say it ended if either does: one from a copy that has yet to see the end says nothing.
fn newer(a: lite::Edge, b: lite::Edge) -> lite::Edge {
	match (a, b) {
		(lite::Edge::Largest(x), lite::Edge::Largest(y)) if x.position > y.position => a,
		(lite::Edge::Largest(x), lite::Edge::Largest(y)) if x.position == y.position => {
			lite::Edge::Largest(lite::Largest {
				position: x.position,
				ended: x.ended || y.ended,
			})
		}
		(lite::Edge::Largest(_), lite::Edge::Empty | lite::Edge::Unknown) => a,
		(_, lite::Edge::Largest(_) | lite::Edge::Empty) => b,
		_ => a,
	}
}

/// The range a copy asks its upstream to place time start `time` with: the group containing
/// it alone, so it delivers nothing another range does not, and readers starting there share
/// it.
fn probe(time: u64) -> lite::Range {
	lite::Range {
		start: Some(lite::Anchor::Time(time)),
		end: Some(lite::Anchor::Time(time)),
		..lite::Range::OPEN
	}
}

/// What a live range of a lite-07 subscription asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
	/// The demand's, which sets where the live feed is.
	Demand,
	/// Where the publisher starts a time start the copy's readers wait on.
	Probe,
	/// A fill's groups.
	Fill,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per track copy, which holds a live stream while anyone reads it, so boxing it would add an allocation per upstream subscription without saving memory"
)]
enum Sub {
	None,
	Active(SubStream),
}

/// Every advertisement the peer currently has live on one announce stream.
///
/// A declined advertisement remains present with no route because the peer still
/// owns its path and announce id until it retracts or restarts it.
struct Announced {
	routes: HashMap<Path, Held>,
	/// The session's announce cap, and one slot taken from it per entry in `routes`.
	slots: crate::session::Slots,
	held: Vec<crate::session::Slot>,
	/// The identity and epoch each advertisement serves, kept while it stands even when
	/// declined, so a restart that attaches it later serves the same stream, and whether
	/// the session minted it.
	identities: HashMap<Path, ((crate::Identity, u64), bool)>,
	minted: Minted,
	/// Attached routes whose request queue woke since the last serve pass. The
	/// driver wakes for every group the session carries, so a pass must cost what
	/// was requested, not every route the peer announced.
	ready: kio::Queue<Path>,
	/// Whether this stream's routes rank as draining. New and reauthorized routes take it
	/// rather than the live signal, so one that changed since the last pass reaches them all
	/// through [`Self::drain`].
	draining: bool,
}

/// What we made of one advertisement the peer holds.
enum Held {
	/// Not in the origin for good: a reflection, or outside our origin's scope.
	Declined,
	/// Outside the session's limit: the route as advertised, attached once a
	/// limit allows it.
	Withheld(crate::origin::RouteInfo),
	/// In the origin, serving requests, with a slot for each place past the first it is filed at.
	Attached {
		route: Box<AnnouncedRoute>,
		_slots: crate::session::Slot,
	},
}

#[cfg(test)]
impl Default for Announced {
	fn default() -> Self {
		Self::new(Default::default(), Default::default())
	}
}

impl Drop for Announced {
	fn drop(&mut self) {
		// The stream closing ends none of its advertisements, which another may still carry.
		for (path, ((identity, _), minted)) in std::mem::take(&mut self.identities) {
			if minted {
				self.minted.release(&path, &identity, false);
			}
		}
	}
}

impl Announced {
	fn new(slots: crate::session::Slots, minted: Minted) -> Self {
		Self {
			routes: HashMap::new(),
			slots,
			held: Vec::new(),
			identities: HashMap::new(),
			minted,
			ready: Default::default(),
			draining: false,
		}
	}

	fn contains(&self, path: &Path) -> bool {
		self.routes.contains_key(path)
	}

	/// Attach a route, queued for its first serve pass.
	fn attach(
		&mut self,
		path: Path,
		route: crate::origin::RouteInfo,
		dynamic: crate::origin::Claim,
		slots: crate::session::Slot,
	) {
		let wake = crate::util::QueueWake::new(path.clone(), self.ready.clone());
		let route = AnnouncedRoute::new(route, dynamic, wake);
		route.waker.wake_by_ref();
		let held = Held::Attached {
			route: Box::new(route),
			_slots: slots,
		};
		self.routes.insert(path, held);
	}

	/// Put the peer's route into the origin, so paths under it resolve through this
	/// session on demand, or hold it back when the session's limit does not cover it.
	/// Returns whether it attached.
	///
	/// Fails with [`Error::TooManyRequests`] once the places it is filed at pass the session's cap.
	fn offer(&mut self, subscriber: &Subscriber, path: Path, route: crate::origin::RouteInfo) -> Result<bool, Error> {
		if !subscriber
			.auth
			.within_limit(crate::auth::Direction::Subscribe, path.as_str())
		{
			tracing::debug!(route = %subscriber.log_path(&path), "withholding announce outside the limit");
			self.routes.insert(path, Held::Withheld(route));
			return Ok(false);
		}
		// `reserve` took the slot of the first place.
		let slots = (self.slots).take(subscriber.origin.places(&path).saturating_sub(1))?;
		// An error means the prefix is outside our origin's scope, so don't serve it.
		match subscriber.origin.forward(&path, route.clone()) {
			Ok(dynamic) => {
				self.attach(path, route, dynamic, slots);
				Ok(true)
			}
			Err(_) => {
				self.declined(path);
				Ok(false)
			}
		}
	}

	fn declined(&mut self, path: Path) {
		// Dropping a replaced route closes its sources.
		self.routes.insert(path, Held::Declined);
	}

	/// Record an advertisement before deciding what to do with it.
	///
	/// The peer owns the prefix from the moment it announces, whatever the receiver makes
	/// of it, so the record is taken up front and every way out of the decision leaves it
	/// standing. Accepting replaces it via [`Self::attach`]. Doing it this way rather than
	/// at each rejection is what stops the next early return from silently freeing a path
	/// the peer still holds.
	/// Only valid on a prefix the peer does not already hold, which the caller establishes
	/// with [`Self::contains`]. Overwriting an attached route is [`Self::declined`]'s job.
	///
	/// Fails with [`Error::TooManyRequests`] once the session holds as many as it allows.
	fn reserve(&mut self, path: Path, identity: Option<(crate::Identity, u64)>) -> Result<(), Error> {
		debug_assert!(!self.routes.contains_key(&path), "reserved a prefix already advertised");
		self.held.push(self.slots.acquire()?);
		let identity = match identity {
			Some(identity) => (identity, false),
			None => ((self.minted.acquire(&path), 0), true),
		};
		self.forget(&path, false);
		self.identities.insert(path.clone(), identity);
		self.routes.insert(path, Held::Declined);
		Ok(())
	}

	/// The identity and epoch the advertisement at `path` serves.
	fn identity(&self, path: &Path) -> Option<(crate::Identity, u64)> {
		self.identities.get(path).map(|(identity, _)| identity.clone())
	}

	/// Drop the identity recorded for `path`, releasing it if the session minted it, and
	/// retiring it if the peer `ended` the advertisement.
	fn forget(&mut self, path: &Path, ended: bool) {
		if let Some(((identity, _), true)) = self.identities.remove(path) {
			self.minted.release(path, &identity, ended);
		}
	}

	fn attached(&mut self, path: &Path) -> Option<&mut AnnouncedRoute> {
		match self.routes.get_mut(path)? {
			Held::Attached { route, .. } => Some(route.as_mut()),
			_ => None,
		}
	}

	/// Retire this session's advertisement without invalidating another live
	/// session from the same peer. Dropping its sources closes their requests.
	fn withdraw(&mut self, path: &Path) {
		self.forget(path, true);
		let Some(held) = self.routes.remove(path) else {
			return;
		};
		self.held.pop();
		if let Held::Attached { route: entry, .. } = held {
			entry.dynamic.withdrawn();
		}
	}

	/// Serve queued requests on every ready route: mint a source per requested
	/// path, answer the requester with its consumer, and hand the source to the
	/// driver's serve machines, which own it from then on.
	fn poll_serve(&mut self, subscriber: &Subscriber, waiter: &kio::Waiter) {
		while let Poll::Ready(Ok(path)) = self.ready.poll_pop(waiter) {
			// A route retired since it woke has nothing left to serve.
			let Some(Held::Attached { route: entry, .. }) = self.routes.get_mut(&path) else {
				continue;
			};
			// No origin node to name before lite-07.
			mint_sources(subscriber, entry, None);
		}
	}

	/// Hold back every attached route `permit` no longer covers, closing its sources (tracks in
	/// flight end on their own gates, with `Unauthorized`) and giving back the slots it took
	/// past its first.
	fn withhold(&mut self, permit: &crate::auth::Permit, subscriber: &Subscriber) {
		for (path, held) in &mut self.routes {
			if let Held::Attached { route, .. } = held
				&& !permit.within_limit(path.as_str())
			{
				tracing::info!(route = %subscriber.log_path(path), "announce no longer authorized");
				*held = Held::Withheld(route.route.clone());
			}
		}
	}

	/// Attach every withheld route `permit` covers.
	fn restore(&mut self, permit: &crate::auth::Permit, subscriber: &Subscriber) -> Result<(), Error> {
		let covered: Vec<_> = (self.routes.iter())
			.filter_map(|(path, held)| match held {
				Held::Withheld(route) if permit.within_limit(path.as_str()) => Some((path.clone(), route.clone())),
				_ => None,
			})
			.collect();
		for (path, mut route) in covered {
			tracing::info!(route = %subscriber.log_path(&path), "announce authorized again");
			route.draining = self.draining;
			self.offer(subscriber, path, route)?;
		}
		Ok(())
	}

	/// Rank every attached route last (the peer sent a GOAWAY or is stale), or not (it is
	/// live again).
	fn drain(&mut self, draining: bool) {
		self.draining = draining;
		for held in self.routes.values_mut() {
			if let Held::Attached { route: entry, .. } = held {
				entry.drain(draining);
			}
		}
	}
}

/// Serve the queued requests on a route whose queue woke: mint a source per requested
/// path, answer the requester with its consumer, and hand the source to the driver's
/// serve machines. Every request through it names `node`, which claims the broadcast
/// (lite-07; none lets the peer select).
fn mint_sources<K: Clone + Send + Sync + 'static>(
	subscriber: &Subscriber,
	entry: &mut AnnouncedRoute<K>,
	node: Option<crate::route::NodeName>,
) {
	let root = subscriber.origin.root();
	// Cleared before polling, so a request landing mid-pass queues the route again.
	entry.wake.popped();
	let cx = std::task::Context::from_waker(&entry.waker);
	while let Poll::Ready(Some(request)) = entry.park.poll(&cx, |waiter| entry.dynamic.poll_requested(waiter)) {
		// The request path is absolute; the wire (and our origin handle)
		// speak paths relative to the session's root.
		let Some(path) = request.path().strip_prefix(root) else {
			// Outside our root: nothing we could name on the wire.
			continue;
		};
		let path = path.clone();
		// A request naming the identity reaches only that stream, so only a source on
		// a wire that cannot name one must stop once the peer no longer selects what
		// minted it.
		let validity = if subscriber.version.has_identity() {
			Default::default()
		} else {
			crate::model::broadcast::RequestValidity::for_source(&entry.dynamic, request.path())
		};
		// The source is whole before the requester sees it: relayed, and with every
		// handler in place, so what it asks for before the serve machine first runs
		// queues instead of failing `NotFound`, and its listing waits for the peer's.
		// Accepted before the push, so the requester holds the source before its serve
		// machine can see it unheld.
		let source = crate::model::broadcast::SourceGuard::new(
			subscriber.origin.create_source(path.clone(), validity),
			subscriber.version.has_datagram_tracks(),
		);
		// A metadata reader gets a copy of its own, filled by a metadata subscription.
		source.serve_format(subscriber.version.meta_format());
		let handlers = crate::model::broadcast::SourceHandlers::new(source.requests());
		request.serve(&*source);
		let _ = subscriber.sources.try_push(MintedSource {
			path,
			identity: entry.route.identity.clone(),
			node,
			source,
			handlers,
			route: Some(entry.live.consume()),
		});
	}
}

/// One received announce: the served route announced into the origin (the
/// advertisement plus its request queue), which mints a source per requested path
/// beneath it.
struct AnnouncedRoute<K = Path> {
	/// The route as last announced (post-charge), so a drain can rank it last
	/// without recomputing the chain.
	route: crate::origin::RouteInfo,
	/// Dropping it retracts the route and rejects its queued requests.
	dynamic: crate::origin::Claim,
	/// Closes as the route goes, which closes every source it minted.
	live: kio::Producer<()>,
	/// Queues this route on its prefix's ready set when its request queue wakes.
	wake: Arc<crate::util::QueueWake<K>>,
	waker: std::task::Waker,
	/// Keeps this route's registration on its request queue alive between passes.
	park: kio::Park,
}

impl<K: Clone + Send + Sync + 'static> AnnouncedRoute<K> {
	fn new(
		route: crate::origin::RouteInfo,
		dynamic: crate::origin::Claim,
		wake: Arc<crate::util::QueueWake<K>>,
	) -> Self {
		Self {
			route,
			dynamic,
			live: Default::default(),
			waker: std::task::Waker::from(wake.clone()),
			wake,
			park: kio::Park::default(),
		}
	}

	/// Update the route metadata without changing its content identity.
	fn update(&mut self, route: crate::origin::RouteInfo) {
		self.route = route.clone();
		let _ = self.dynamic.update(route);
	}

	/// Rank the route last (the peer sent a GOAWAY or is stale), or not: every other
	/// candidate outranks a draining one while it stays selectable as the last path, at its
	/// real cost.
	fn drain(&mut self, draining: bool) {
		if self.route.draining == draining {
			return;
		}
		self.route.draining = draining;
		let _ = self.dynamic.update(self.route.clone());
	}
}

/// How a [`TrackServe`] run ends.
enum ServeEnd {
	/// The upstream FIN'd: the track is over for good.
	Finished,
	/// The route or session failed: abort the track so the origin serves it from
	/// another source.
	GiveBack(Error),
	/// No consumers or in-flight fetches remain; the owner must commit the idle abort.
	Idle,
}

/// Serves one requested track for a relay: owns this session's copy of the
/// track (pumped into the origin's logical track), driving the single upstream
/// subscription (opened lazily on the first downstream subscriber, canceled when
/// the last one leaves) concurrently with any number of one-shot fetches.
#[derive(Clone)]
struct TrackServe {
	validity: crate::model::broadcast::RequestValidity,
	/// The advertisement that minted this source, absent for standalone test sources.
	route: Option<kio::Consumer<()>>,
	/// The source broadcast, which a lite-05/06 track adds its name's datagram track to.
	/// Absent for standalone test sources.
	source: Option<crate::broadcast::Producer>,
	subscriber: Subscriber,
	path: Path,
	/// The identity to ask for; the peer refuses a request for another.
	identity: Option<crate::Identity>,
	/// The node to ask for (lite-07), or none to let the peer select.
	node: Option<crate::route::NodeName>,
	name: String,
	/// Whether this serves the track's metadata copy, asking with a metadata subscription
	/// (lite-07 `Meta`) for each frame's header alone.
	meta: bool,
}

impl TrackServe {
	/// Close the source before failing a copy or a request with the session's end. The front
	/// reads whether a source is closing from its broadcast, and takes a failure from a source
	/// still open as the track's verdict: a session that failed its copies before closing their
	/// sources would end tracks its relay could resume on the next route.
	fn close_if_ending(&self) {
		if let Some(source) = &self.source
			&& self.subscriber.session.poll_ending(&kio::Waiter::noop()).is_ready()
		{
			source.close();
		}
	}

	/// Watches whether the session still lets us receive this broadcast from the peer:
	/// our grant, and the ceiling on what the peer may publish.
	fn gate(&self) -> crate::auth::Gate {
		if self.route.is_none() {
			return crate::auth::Gate::direct(self.subscriber.auth.clone(), self.path.clone());
		}
		crate::auth::Gate::new(
			self.subscriber.auth.clone(),
			self.path.clone(),
			crate::auth::Direction::Subscribe,
		)
	}

	/// Apply a subscription-demand change: hand back an [`Establish`] to open the
	/// upstream SUBSCRIBE on the first subscriber, buffer a SUBSCRIBE_UPDATE while
	/// live (the caller flushes), or cancel outright when the last one leaves.
	fn begin_subscription(
		&self,
		producer: &mut track::Producer,
		sub: &mut Sub,
		pref: Option<Subscription>,
		range_fills: &mut RangeFills,
		supports_update: bool,
	) -> Result<Begin, Error> {
		let opening = matches!(sub, Sub::None);
		// Lite-07 asks the held fills' groups through the same subscription. Demand leaving
		// while they are out keeps what it asked until they are answered, rather than retire
		// the live feed's ranges under a subscription that still runs.
		let none = FillAsk::default();
		let ranged = self.subscriber.version.has_ranges();
		let fills = match ranged {
			true => &range_fills.ask,
			false => &none,
		};
		let pref = match (pref, &*sub) {
			(None, Sub::Active(active)) if !fills.is_empty() => active.demand.clone(),
			(pref, _) => pref,
		};
		let idle = producer.idle_newest().filter(|_| opening);
		let needs_edge = pref.as_ref().is_some_and(Subscription::needs_edge);
		let request = self.wire_request(pref, idle);
		// The demand's ranges and the fills' groups, widened together until they fit.
		let (request, groups) = match ranged {
			true => {
				let next = match &*sub {
					Sub::Active(active) => active.live.next(),
					Sub::None => 0,
				};
				let (demand, demand_ranges, max_age) = match request {
					Some(request) => (Some(request.subscription), request.ranges, request.max_age),
					None => (None, Vec::new(), None),
				};
				let asks = demand.as_ref().map_or(&[][..], |demand| &demand.asks[..]);
				let joins = demand.as_ref().map_or(&[][..], |demand| &demand.joins[..]);
				let count = demand_ranges.len() + asks.len() + joins.len() + fills.groups.iter().count();
				let fields = self.subscribe_fields(demand.as_ref().unwrap_or(&FillAsk::subscription()));
				let budget = fit::Budget::new(self.subscriber.version, fields, next, count);
				let (mut demand_ranges, groups) = fit::fit(demand_ranges, &fills.groups, &range_fills.avoid(), budget)?;
				// A fill's range starting past its run speaks only while that run is asked whole.
				range_fills.retire_skipped(&groups);
				// The probes the readers' asks need, as many as fit beside the rest: those left out
				// go once an answer lets the readers waiting on others go.
				let active = match &*sub {
					Sub::Active(active) => Some(active),
					Sub::None => None,
				};
				if let Some(active) = active {
					active.coalesce_joins(&mut demand_ranges);
				}
				let (probes, reasked) = wanted_probes(active, asks, joins, &demand_ranges);
				// A probe asks on behalf of the demand's readers, at what the demand asks as a whole.
				let policy = demand.as_ref().map(Subscription::policy).unwrap_or_default();
				let probes = probes.into_iter().map(|probe| probe.with_policy(policy)).collect();
				let fill_ranges: Vec<_> = range_fills.ask.wire(&groups).collect();
				let probes = budget.fit_after(demand_ranges.iter().chain(&fill_ranges), probes);
				let reasked = fitted_reasks(active, reasked, &probes);
				(
					demand.map(|demand| (demand, demand_ranges, probes, reasked, max_age)),
					groups,
				)
			}
			false => (
				request.map(|request| {
					let Request {
						subscription,
						ranges,
						max_age,
					} = request;
					(subscription, ranges, Vec::new(), Default::default(), max_age)
				}),
				Default::default(),
			),
		};
		let fills = match ranged {
			true => &range_fills.ask,
			false => &none,
		};
		// What goes on the wire: the demand's ranges, then the fills', each at its own priority
		// and order, under the demand's other parameters. The demand alone sets the floor.
		let request = match request {
			Some((demand, demand_ranges, probes, reasked, max_age)) => {
				let mut ranges = demand_ranges.clone();
				ranges.extend(probes.iter().copied());
				ranges.extend(fills.wire(&groups));
				Some(Wire {
					ranges,
					subscription: demand.clone(),
					demand: Some(demand),
					demand_ranges,
					probes: probes.len(),
					reasked,
					max_age,
				})
			}
			None if fills.is_empty() => None,
			None => Some(Wire {
				subscription: FillAsk::subscription(),
				demand: None,
				demand_ranges: Vec::new(),
				probes: 0,
				reasked: Default::default(),
				ranges: fills.wire(&groups).collect(),
				max_age: None,
			}),
		};

		match request {
			Some(wire) => {
				match sub {
					// Open an upstream SUBSCRIBE for the first subscriber. Its terms are new, so a
					// stale run an earlier subscription reported is no verdict on them.
					Sub::None => {
						producer.supersede_stale();
						let backlog = self.asks_backlog(&wire.ranges, wire.max_age);
						if backlog {
							producer.edge_past_backlog();
						}
						let probe = (backlog && needs_edge).then(|| EdgeProbe::new(self, wire.subscription.policy()));
						Ok(Begin::Establish(self.prepare_establish(producer, wire, &groups), probe))
					}
					Sub::Active(active) => {
						let Wire {
							subscription,
							demand,
							demand_ranges,
							probes,
							reasked,
							ranges,
							max_age,
						} = wire;
						// Downstream preferences changed: forward them upstream as a
						// SUBSCRIBE_UPDATE (Lite03+ only; older peers can't carry one).
						let start_moved = demand.is_some() && active.start != subscription.start();
						let terms = (active.priority, active.order, active.max_delay);
						let live = active.live.unchanged();
						let policy = lite::Policy::top(ranges.iter().map(lite::Range::policy));
						(active.priority, active.order) = (policy.priority, policy.order);
						active.max_delay = max_age;
						if let Some(age) = max_age {
							active.drop_budget = Some(active.drop_budget.map_or(age, |old| old.min(age)));
						}
						// A lowered floor owes groups nobody asked for until now, in the session's
						// tail as well as in the track's arrivals, which its start declaration
						// restarts.
						let lowered = subscription.start().map(|start| {
							let floor = active.start.or(active.started.flatten());
							start..floor.unwrap_or(u64::MAX)
						});
						// So do changed ranges that keep the floor, such as a widening that joins
						// two: each gap they reach waits a fresh grace, which only delays giving up
						// on one still owed.
						let fills = ranges.len() - demand_ranges.len() - probes;
						let (edit, changed) = active.edit(&ranges, (probes, fills), &reasked)?;
						// Before the update reaches the wire, as the SUBSCRIBE did.
						producer.judge_under(narrowest(&active.live));
						let widened = (changed && demand.is_some())
							.then(|| subscription.start().or(active.started.flatten()).unwrap_or(0)..u64::MAX);
						if let Ok(mut tail) = active.tail.write() {
							tail.follow(producer, track::budget(max_age));
							let now = self.subscriber.runtime.now();
							for groups in lowered.into_iter().chain(widened) {
								tail.demand(groups, now);
							}
							// So do the groups a fill newly asks for.
							for groups in groups.iter() {
								let asked = active.fill_groups.gaps(groups).collect::<Vec<_>>();
								for groups in asked {
									tail.demand(groups, now);
								}
							}
						}
						active.fill_groups = groups;
						active.demand = demand;
						active.start = subscription.start();
						active.fed_dirty = true;
						if supports_update {
							// The floor follows the requested start, in both directions:
							// moving below a declared SUBSCRIBE_START reopens those groups
							// (the peer may serve them now), moving forward retires the
							// skipped range (the peer stops serving it, and no fresh START
							// will say so), and dropping to the live edge clears it until
							// the next declaration. A buffered START re-applies only if the
							// start returns to the demand that produced it (see
							// `SubStream::requested`).
							// Lite-07 declares from each live range's reported start instead, pending
							// while a range the update adds that may start lower awaits SUBSCRIBE_START.
							if active.live.reports_starts() {
								active.declare(producer);
							} else if start_moved {
								let _ = producer.start_at(active.start);
							}
							// One restating what is live tells the publisher nothing, as when a join's
							// tick moves while its probe is still unanswered: joins coalesce.
							if edit != live || terms != (active.priority, active.order, active.max_delay) {
								if let Some(cap) = subscription.cap.filter(|cap| cap.frame != 0)
									&& let Some(entry) = self.subscriber.subscribes.lock().get_mut(&active.id)
								{
									entry.mark_capped(cap.group);
								}
								buffer_update(active, edit)?;
							}
						}
						Ok(Begin::None)
					}
				}
			}
			None => {
				// Last subscriber left: cancel the upstream subscription outright. An
				// idle subscription still streams every group into a cache nobody
				// reads, and the upstream counts it as a live viewer of the broadcast.
				// A returning subscriber re-establishes from the current demand.
				if let Sub::Active(mut active) = std::mem::replace(sub, Sub::None) {
					// The copy is still held: what it cached goes stale from here, unless the
					// subscription only filled it and never fed it live. The entry leaves first, so
					// no stream opens a group into the idle copy, but drops only after, since it
					// cancels the groups its accept opened for streams still parked: the copy lets
					// go of those as of every group this feed left unfinished.
					let entry = self.subscriber.subscribes.lock().remove(&active.id);
					if active.demand.is_some() {
						producer.set_idle();
					}
					drop(entry);
					if self.subscriber.version.keeps_subscribe_open() {
						// On lite-07, a clean FIN means "no further updates; deliver what was
						// requested", so cancelling an active subscription must reset it instead.
						active.stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
						active.stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					} else if active.stream.writer.is_flushed() {
						// A FIN would cut short an update still waiting on credit: dropping the
						// stream resets it instead.
						let _ = active.stream.writer.finish();
					}
					tracing::debug!(track = %self.name, "subscribe canceled (idle)");
				}
				Ok(Begin::None)
			}
		}
	}

	/// The bytes a SUBSCRIBE for `subscription` takes besides its ranges, at the widest id,
	/// measured with the smallest range, since it carries at least one.
	fn subscribe_fields(&self, subscription: &Subscription) -> usize {
		let msg = lite::Subscribe {
			identity: self.identity.clone(),
			node: self.node,
			id: u64::MAX,
			broadcast: self.path.clone(),
			track: self.name.as_str().into(),
			priority: subscription.policy().priority,
			max_delay: subscription.max_age(),
			ranges: vec![lite::Range::OPEN],
			order: subscription.policy().order,
			meta: self.meta,
		};
		// One that can't go out leaves no room, and fails as it would have.
		let version = self.subscriber.version;
		// Reserve the variable-length strings and room for the ID, lengths and open range.
		// Only the size is needed, so keep the scratch buffer out of Bytes.
		let strings =
			self.path.as_str().len() + self.name.len() + self.identity.as_ref().map_or(0, |id| id.as_str().len());
		let mut buf = Vec::with_capacity(strings + 4 * crate::coding::varint::MAX_LEN);
		msg.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
			.map_or(usize::MAX, |()| buf.len())
	}

	/// What a SUBSCRIBE carries for the demand `pref`: the subscription and its ranges, or
	/// `None` when it asks for nothing.
	///
	/// `idle` when this opens a subscription for a copy whose newest cached group, while
	/// idle, is its first.
	fn wire_request(&self, pref: Option<Subscription>, idle: Option<u64>) -> Option<Request> {
		// A reader covering no group may still need the live edge, which only an answer to a range
		// following it says: ask as the narrowest such range does.
		let pref = pref.map(|sub| match sub.feed && sub.ranges.iter().all(track::Range::is_empty) {
			true => sub.with_ranges([track::Range::from(track::Start::LATEST)]),
			false => sub,
		});
		// An empty half-open range asks for nothing, and the wire cannot say that: its
		// bounds are inclusive, so the nearest encoding either hands back the position
		// the caller excluded or inverts the range outright once the two bounds meet. No
		// demand at all is the faithful translation. An absent start is the live edge, wherever that lands, so the only end that is
		// certainly empty is the very first position, which is what `Position::default()`
		// stands in for.
		let subscription = pref.filter(|sub| sub.end().is_none_or(|end| end > sub.start().unwrap_or_default()))?;
		// Read before the span narrows: a span from a start is history, which drops the max of
		// every live join it covers.
		let max_age = subscription.max_age();
		let ranged = self.subscriber.version.has_ranges();
		// Lite-07 carries every range asked for; an older wire one span covering them.
		let mut subscription = match ranged {
			true => subscription,
			false => wire_span(subscription),
		};
		// An idle copy is asked from the head of the newest group it cached when
		// the subscriber has no start of its own: a quiet track (a catalog) sends
		// that group again, which says the cache is current. A lite-07 list keeps
		// any range of its own, so only one asking just for the oldest group onward
		// counts: a live join keeps its range, which the publisher places behind its own
		// live edge, so the join reaches back past what the copy holds. A copy that cached
		// nothing keeps the subscriber's ranges: no start would widen a live viewer's ask to
		// every group from the oldest.
		let newest = idle.filter(|_| {
			subscription.start().is_none() && (!ranged || subscription.ranges.iter().all(track::Range::is_all))
		});
		if let Some(newest) = newest {
			subscription = subscription.with_start(newest);
		}
		// A wire without frame bounds asks the group whole.
		if !self.subscriber.version.has_frame_bounds() {
			subscription.resume = None;
		}
		let ranges = wire_ranges(&subscription, ranged)?;
		Some(Request {
			subscription,
			ranges,
			max_age,
		})
	}

	/// Open the SUBSCRIBE for `pref` alongside the TRACK still waiting on its TRACK_INFO,
	/// registered with its copy pending. `None` when it asks for nothing.
	fn pipeline(&self, pref: Subscription) -> Result<Option<Pipelined>, Error> {
		// A copy not accepted yet caches nothing.
		let Some(mut request) = self.wire_request(Some(pref.clone()), None) else {
			return Ok(None);
		};
		let backlog = self.asks_backlog(&request.ranges, request.max_age);
		if self.subscriber.version.has_ranges() {
			let fields = self.subscribe_fields(&request.subscription);
			let budget = fit::Budget::new(self.subscriber.version, fields, 0, request.ranges.len());
			request.ranges = fit::fit(request.ranges, &Default::default(), &Default::default(), budget)?.0;
		}
		let probe = (backlog && pref.needs_edge()).then(|| EdgeProbe::new(self, pref.policy()));
		let establish = self.register(request, None);
		Ok(Some(Pipelined {
			pref,
			backlog,
			probe,
			state: PipelinedState::Opening(establish),
		}))
	}

	/// Whether a subscription asking `ranges` under `max_age` is served groups from before the
	/// live edge with nothing saying where that is, on a wire whose SUBSCRIBE_START names only
	/// where the feed starts. Lite-05 starts at the latest group when no start is named, and
	/// lite-06 when no older group is fresh enough: the first group is the edge then, unless the
	/// range ends, which a later join does not.
	fn asks_backlog(&self, ranges: &[lite::Range], max_age: Option<Duration>) -> bool {
		let version = self.subscriber.version;
		let latest = |range: &lite::Range| {
			range.end.is_none()
				&& match version.resolves_start() {
					true => max_age == Some(Duration::ZERO),
					false => matches!(range.start, None | Some(lite::Anchor::Live { .. })),
				}
		};
		version.fills_from_start() && !ranges.iter().all(latest)
	}

	/// Allocate the id, set the demand floor, and register the subscription, so the
	/// returned [`Establish`] can put the SUBSCRIBE on the wire.
	///
	/// The subscription's bounds come straight from the demand aggregate.
	fn prepare_establish(
		&self,
		producer: &mut track::Producer,
		wire: Wire,
		fills: &rangemap::RangeSet<u64>,
	) -> Establish {
		let Wire {
			subscription,
			demand,
			demand_ranges,
			probes,
			reasked: _,
			ranges,
			max_age,
		} = wire;
		// One asking only for fills is no live feed, so it leaves the floor alone.
		if demand.is_some() {
			self.request_floor(producer, subscription.start());
		}
		// Before the SUBSCRIBE reaches the wire, whose publisher may judge a group too old under
		// any live join it asks from then on.
		producer.judge_under(narrowest(&lite::LiveRanges::new(self.subscriber.version, &ranges)));
		let framing = lite::Framing::new(producer.info(), self.subscriber.version);
		let request = Request {
			subscription,
			ranges,
			max_age,
		};
		let mut establish = self.register(
			request,
			Some(Accepted {
				recovery: None,
				producer: producer.clone(),
				framing,
			}),
		);
		establish.demand = demand;
		establish.demand_ranges = demand_ranges;
		establish.probes = probes;
		establish.fill_groups = fills.clone();
		establish
	}

	/// The floor tracks the requested start until this subscription's own
	/// SUBSCRIBE_START refines it: the peer never serves below the request, a
	/// previous subscription's declaration must not outlive its demand, and
	/// live-edge demand (None) starts with no floor at all. Lite-06+ only resolves
	/// the start with its SUBSCRIBE_START, so until then the floor is just a request.
	fn request_floor(&self, producer: &mut track::Producer, floor: Option<u64>) {
		let _ = match self.subscriber.version.resolves_start() {
			true => producer.request_start(floor),
			false => producer.start_at(floor),
		};
	}

	/// Give a pipelined subscription its accepted copy, the target its parked group streams
	/// resume into, before which none of them reached a reader: its publisher may have judged
	/// one too old under `judging`, the narrowest live join the subscription asked.
	fn accept_pipelined(&self, id: u64, producer: &track::Producer, judging: Duration) {
		producer.judge_under(judging);
		let framing = lite::Framing::new(producer.info(), self.subscriber.version);
		let mut subscribes = self.subscriber.subscribes.lock();
		let Some(entry) = subscribes.get_mut(&id) else {
			return;
		};
		let copy = Accepted {
			recovery: None,
			producer: producer.clone(),
			framing,
		};
		entry.accept(copy, self.subscriber.version, self.subscriber.runtime.now());
	}

	/// Allocate the id and register the subscription, so the returned [`Establish`] can
	/// put the SUBSCRIBE on the wire.
	///
	/// Registration happens here, before any of it reaches the transport: `id` is
	/// live the moment the peer reads it, and a publisher may serve its first group
	/// immediately, so a late insert races the group stream (a group whose id isn't
	/// in the map yet is dropped, stalling the track forever). The caller
	/// deregisters `id` if the establish fails.
	fn register(&self, request: Request, copy: Option<Accepted>) -> Establish {
		let Request {
			subscription,
			ranges,
			max_age,
		} = request;
		let id = self.subscriber.next_id.fetch_add(1, atomic::Ordering::Relaxed);

		tracing::debug!(id, broadcast = %self.subscriber.log_path(&self.path), track = %self.name, "subscribe started");

		// A pipelined SUBSCRIBE has no copy, so no max age, until it is adopted. Lite-07 names
		// every start, so its tail waits out no grace.
		let tail = match self.subscriber.version.has_skip() {
			true => Tail::proven(),
			false => Tail::new(tail::grace(track::budget(max_age))),
		};
		let tail = kio::Producer::new(tail);
		if let Some(copy) = &copy
			&& let Ok(mut tail) = tail.write()
		{
			tail.follow(&copy.producer, track::budget(max_age));
		}
		let mut entry = TrackEntry::new(copy, tail.clone());
		if let Some(cap) = subscription.cap.filter(|cap| cap.frame != 0) {
			entry.mark_capped(cap.group);
		}
		let version = self.subscriber.version;
		if version.has_datagrams() && !version.has_datagram_tracks() {
			entry.legacy = Some(self.subscriber.legacy_target(&self.name));
		}
		self.subscriber.subscribes.lock().insert(id, entry);

		let session = self.subscriber.session.clone();
		Establish {
			open: Default::default(),
			stall: Default::default(),
			validity: self.validity.start(),
			serve: self.clone(),
			_working: session.work().start(),
			closed: session.clone(),
			session,
			id,
			demand: Some(subscription.clone()),
			demand_ranges: ranges.clone(),
			probes: 0,
			fill_groups: Default::default(),
			fills_changed: false,
			subscription,
			ranges,
			max_age,
			tail,
			parked: false,
			fin: false,
			state: EstablishState::Start,
		}
	}

	/// Test shim: apply one demand change,
	/// driving the establish (or the update flush) to completion inline.
	#[cfg(test)]
	async fn handle_subscription(
		&self,
		producer: &mut track::Producer,
		sub: &mut Sub,
		pref: Option<Subscription>,
		supports_update: bool,
	) -> Result<(), Error> {
		match self.begin_subscription(producer, sub, pref, &mut RangeFills::default(), supports_update)? {
			Begin::Establish(est, _) => {
				let mut est = Box::new(est);
				let id = est.id;
				match kio::wait(move |waiter| est.poll(waiter)).await {
					Ok(active) => *sub = Sub::Active(active),
					Err(err) => {
						self.subscriber.remove_subscribe(id);
						return Err(err);
					}
				}
			}
			Begin::None => {
				if let Sub::Active(active) = sub {
					kio::wait(|waiter| active.stream.writer.poll_flush(waiter)).await?;
				}
			}
		}
		Ok(())
	}
}

/// What a demand change asks the serve loop to do next.
enum Begin {
	/// Nothing further: the update (if any) sits in the active stream's write
	/// buffer, flushed by the loop.
	None,
	/// Open an upstream SUBSCRIBE for the first subscriber, and first the probe it needs.
	Establish(Establish, Option<EdgeProbe>),
}

/// Asks a lite-05/06 publisher which group is its newest, for live joins on a subscription
/// served a backlog (see [`TrackServe::asks_backlog`]): neither SUBSCRIBE_START nor the first
/// group to land says. It is a subscription of its own for the latest group with no max age,
/// ending at the first group header it is sent. Its group streams stay parked, unread, since
/// the subscription it is asked for delivers the same groups.
///
/// Opened before that subscription when a join is already waiting: a publisher breaks a priority
/// tie by the lower id, so the answer never waits behind the backlog.
struct EdgeProbe {
	subscriber: Subscriber,
	id: u64,
	state: EdgeProbeState,
}

enum EdgeProbeState {
	Opening(Box<Establish>),
	Open {
		active: Box<SubStream>,
		/// The start its SUBSCRIBE_START named, and when to stop waiting for that group's
		/// stream, which may have been reset before its header arrived. A relay may name one its
		/// source started at, older than its newest, so a group says better.
		started: Option<(u64, crate::clock::Deadline)>,
	},
	/// It could not be sent.
	Failed,
}

impl EdgeProbe {
	/// Register the probe, at the `policy` of the subscription it is asked for.
	fn new(serve: &TrackServe, policy: track::Policy) -> Self {
		let latest =
			Subscription::default().with_ranges([track::Range::from(track::Start::LATEST).with_policy(policy)]);
		let request = serve
			.wire_request(Some(latest), None)
			.expect("a live join asks for groups");
		let establish = serve.register(request, None);
		// The subscription it is asked for carries the datagrams.
		if let Some(entry) = serve.subscriber.subscribes.lock().get_mut(&establish.id) {
			entry.legacy = None;
		}
		Self {
			subscriber: serve.subscriber.clone(),
			id: establish.id,
			state: EdgeProbeState::Opening(Box::new(establish)),
		}
	}

	/// Send the SUBSCRIBE, `Ready` once it is on the wire or can't be. One whose stream credit
	/// stopped returning gives up, so no join waits for good on a peer that holds it all.
	fn poll_send(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let EdgeProbeState::Opening(establish) = &mut self.state else {
			return Poll::Ready(());
		};
		self.state = match establish.poll(waiter) {
			Poll::Ready(Ok(active)) => EdgeProbeState::Open {
				active: Box::new(active),
				started: None,
			},
			Poll::Ready(Err(err)) => {
				tracing::debug!(id = self.id, %err, "live edge probe failed");
				EdgeProbeState::Failed
			}
			Poll::Pending => {
				ready!((establish.stall).poll(&establish.open, &self.subscriber.runtime, waiter));
				EdgeProbeState::Failed
			}
		};
		Poll::Ready(())
	}

	/// The publisher's newest group, or `None` when it never says.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		ready!(self.poll_send(waiter));
		let EdgeProbeState::Open { active, started } = &mut self.state else {
			return Poll::Ready(None);
		};
		let tail = active.tail.consume();
		if let Poll::Ready(first) = tail.poll(waiter, |tail| match tail.first_group() {
			Some(first) => Poll::Ready(first),
			None => Poll::Pending,
		}) {
			return Poll::Ready(first.ok());
		}
		let mut budget = kio::coop::Budget::new(32);
		while let Poll::Ready(response) = active.stream.reader.poll_recv::<lite::SubscribeResponse>(waiter) {
			match response {
				Recv::Message(lite::SubscribeResponse::Start(start)) => {
					*started = start.start.map(|start| {
						let grace = tail::grace(Duration::ZERO);
						(start, crate::clock::Deadline::after(&self.subscriber.runtime, grace))
					});
				}
				Recv::Message(_) => {}
				// The track ended.
				Recv::Ended => return Poll::Ready(started.as_ref().map(|(start, _)| *start)),
				Recv::Malformed(err) => {
					protocol_violation(&self.subscriber.session, err);
					return Poll::Ready(None);
				}
				Recv::Reset(..) | Recv::Truncated(_) => return Poll::Ready(None),
			}
			ready!(budget.poll_yield(waiter));
		}
		match started {
			Some((start, deadline)) => deadline.poll(waiter).map(|()| Some(*start)),
			None => Poll::Pending,
		}
	}
}

impl Drop for EdgeProbe {
	fn drop(&mut self) {
		// Its parked group streams end with the entry, and dropping its own stream resets it.
		self.subscriber.remove_subscribe(self.id);
	}
}

/// Buffer the current SUBSCRIBE parameters as the next update, with `ranges` the change to
/// the live ranges. The caller flushes. It reopens nothing: every drop the publisher sent,
/// a stale one included, stays final on the subscription.
fn buffer_update(active: &mut SubStream, ranges: lite::RangeEdit) -> Result<(), Error> {
	active.stream.writer.buffer(&lite::SubscribeUpdate {
		wanted_group: active.wanted,
		priority: active.priority,
		max_delay: active.max_delay,
		ranges,
		order: active.order,
	})
}

/// What a subscription puts on the wire: its parameters, the demand it asks for, and the
/// ranges, the demand's first, then its probes, then the held fills'.
struct Wire {
	subscription: Subscription,
	demand: Option<Subscription>,
	demand_ranges: Vec<lite::Range>,
	/// How many probes follow the demand's ranges.
	probes: usize,
	/// The live probes to ask afresh; see [`SubStream::probes`].
	reasked: std::collections::BTreeSet<u64>,
	ranges: Vec<lite::Range>,
	/// See [`Request::max_age`].
	max_age: Option<Duration>,
}

/// A demand as a SUBSCRIBE carries it.
struct Request {
	/// The demand, narrowed to one span on a wire without ranges.
	subscription: Subscription,
	ranges: Vec<lite::Range>,
	/// The `Subscriber Max Age` a wire before lite-07 carries: the demand's widest live
	/// join's max, read before its span narrows.
	max_age: Option<Duration>,
}

/// Opens the upstream SUBSCRIBE control stream: send the request, then (pre
/// lite-05) wait for the SUBSCRIBE_OK. Resolves with the live [`SubStream`];
/// the caller deregisters the id on failure.
struct Establish {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	/// Lite-07 with live demand, not one-shot: whether that credit stopped returning.
	stall: crate::transport::open::Stall,
	validity: crate::model::broadcast::RequestValidity,
	serve: TrackServe,
	session: Transport,
	// A dedicated close-watch handle for the SUBSCRIBE_OK wait.
	closed: Transport,
	id: u64,
	/// The parameters the SUBSCRIBE carries.
	subscription: Subscription,
	/// The demand it asks for, `None` when it asks only for fills.
	demand: Option<Subscription>,
	/// The demand's ranges, which come first on the wire.
	demand_ranges: Vec<lite::Range>,
	/// How many probes follow them.
	probes: usize,
	/// Fill preferences changed while opening and need an update once active.
	fills_changed: bool,
	/// The groups it asks for fills.
	fill_groups: rangemap::RangeSet<u64>,
	/// The ranges the SUBSCRIBE carries: the demand's, its probes, then the fills'.
	ranges: Vec<lite::Range>,
	/// See [`Request::max_age`].
	max_age: Option<Duration>,
	tail: kio::Producer<Tail>,
	/// Its group streams stay parked once it is active; see [`SubStream::parked`].
	parked: bool,
	/// Lite-07: send clean FIN right after flushing SUBSCRIBE (one-shot, 1 RTT total).
	fin: bool,
	/// Holds the session busy while the SUBSCRIBE opens.
	_working: crate::session::Working,
	state: EstablishState,
}

#[kio::machine(self.state: EstablishState)]
impl Establish {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<SubStream, Error>> {
		#[every_poll]
		self.validity.check(waiter)?;

		let mut stream: Stream<Transport, Version> = wait!(Open => {
			let version = self.serve.subscriber.version;
			let opened = Stream::poll_open(&self.session, &mut self.open, version, waiter);
			// A lite-07 live subscription's TRACK stays open until this answers, so credit held
			// by subscriptions that never end could leave both waiting for good. A one-shot
			// recovery holds no TRACK, so it waits like a fill.
			if opened.is_pending()
				&& version.keeps_subscribe_open()
				&& self.demand.is_some()
				&& !self.fin
				&& self.stall.poll(&self.open, &self.serve.subscriber.runtime, waiter).is_ready()
			{
				return Poll::Ready(Err(Error::StreamCredit));
			}
			opened
		})?;
		let policy = self.policy();
		let msg = lite::Subscribe {
			identity: self.serve.identity.clone(),
			node: self.serve.node,
			id: self.id,
			broadcast: self.serve.path.clone(),
			track: self.serve.name.as_str().into(),
			priority: policy.priority,
			max_delay: self.max_age,
			ranges: self.ranges.clone(),
			order: policy.order,
			meta: self.serve.meta,
		};
		stream = stream.with_stats(self.serve.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Subscribe)?;
		stream.writer.buffer(&msg)?;
		wait!(Send => stream.writer.poll_flush(waiter))?;
		if self.fin {
			stream.writer.finish()?;
		}
		if self.serve.subscriber.version.has_track_stream() {
			return Poll::Ready(Ok(self.activate(stream, false)));
		}

		// Older drafts: the first SUBSCRIBE_OK confirms it. Bail if the session dies
		// meanwhile; a dying route hands the assignment back through the serve loop's
		// teardown instead.
		let resp = wait!(WaitOk => {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err)));
			}
			stream.reader.poll_recv::<lite::SubscribeResponse>(waiter).map(|received| received.required(&self.serve.subscriber.session))
		})?;
		if !matches!(resp, lite::SubscribeResponse::Ok(_)) {
			return Poll::Ready(Err(protocol_violation(
				&self.serve.subscriber.session,
				"expected SUBSCRIBE_OK",
			)));
		}
		Poll::Ready(Ok(self.activate(stream, true)))
	}

	/// Give up on the SUBSCRIBE, resetting it with `err` if it reached the wire.
	fn abort(self, err: &Error) {
		self.serve.subscriber.remove_subscribe(self.id);
		if let EstablishState::Send(EstablishStateSend { stream })
		| EstablishState::WaitOk(EstablishStateWaitOk { stream }) = self.state
		{
			stream.writer.abort(err);
		}
	}

	/// What the ranges ask as a whole: the one priority and order a wire before lite-07
	/// carries, whose one range carries them too.
	fn policy(&self) -> lite::Policy {
		lite::Policy::top(self.ranges.iter().map(lite::Range::policy))
	}

	/// The live subscription, `answered` once the publisher's first response arrived.
	fn activate(&self, stream: Stream<Transport, Version>, answered: bool) -> SubStream {
		let policy = self.policy();
		let demand = self.demand_ranges.len();
		let probes = demand + self.probes;
		let live = lite::LiveRanges::new(self.serve.subscriber.version, &self.ranges);
		SubStream {
			unanswered: (!answered).then(|| self.validity.clone()),
			stream,
			id: self.id,
			max_delay: self.max_age,
			drop_budget: self.max_age,
			stale_cap: cap_of(&live),
			start: self.subscription.start(),
			live,
			demand: self.demand.clone(),
			// The ranges take Range IDs in order: the demand's, its probes, then the fills'.
			probe_ids: (demand as u64..probes as u64).collect(),
			fill_ids: (probes as u64..self.ranges.len() as u64).collect(),
			fill_groups: self.fill_groups.clone(),
			priority: policy.priority,
			order: policy.order,
			requested: self.subscription.start(),
			tail: self.tail.clone(),
			started: None,
			went_live: false,
			finishing: None,
			parked: self.parked,
			starts: Default::default(),
			join_ticks: Default::default(),
			join_budgets: Default::default(),
			declared: None,
			end: None,
			wanted: None,
			held: None,
			fed_dirty: true,
			_working: self.session.work().start(),
		}
	}
}

/// A SUBSCRIBE sent alongside its TRACK, before the TRACK_INFO its copy is accepted with.
struct Pipelined {
	/// The demand it asked for, which later demand changes are measured against.
	pref: Subscription,
	/// Whether it asked for a backlog; see [`TrackServe::asks_backlog`].
	backlog: bool,
	/// What asks where the live edge is, for the copy once accepted.
	probe: Option<EdgeProbe>,
	state: PipelinedState,
}

enum PipelinedState {
	Opening(Establish),
	Open(SubStream),
}

impl Pipelined {
	/// Drive the SUBSCRIBE onto the wire; its responses wait for the accept. Only a failure
	/// to send it is ready.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		if let Some(probe) = &mut self.probe {
			let _ = probe.poll_send(waiter);
		}
		let PipelinedState::Opening(establish) = &mut self.state else {
			return Poll::Pending;
		};
		match ready!(establish.poll(waiter)) {
			Ok(active) => {
				self.state = PipelinedState::Open(active);
				Poll::Pending
			}
			Err(err) => Poll::Ready(err),
		}
	}

	/// Give up on the subscription with its track, resetting it with `err`.
	fn abort(self, serve: &TrackServe, err: &Error) {
		match self.state {
			PipelinedState::Opening(establish) => establish.abort(err),
			PipelinedState::Open(active) => {
				serve.subscriber.remove_subscribe(active.id);
				active.stream.writer.abort(err);
			}
		}
	}
}

/// Drives one [`TrackServe`]: the TRACK_INFO fetch, then the serve loop, then
/// the teardown that decides how the origin sees this copy end.
struct TrackServeRun {
	serve: TrackServe,
	state: TrackRunState,
	/// Cancels the track once the session stops allowing its broadcast.
	gate: crate::auth::Gate,
	/// Lite-05/06: the name's datagram track, taking the datagrams its subscription carries.
	datagrams: Option<SharedDatagrams>,
	/// The copy once the publisher finished it, still serving fills below its end.
	finished: Option<Box<FinishedServe>>,
}

/// A copy whose publisher finished the track, which still takes a group below its end that a
/// reader misses or fetches, as a local [`track::Finished`] does. Its subscription is over,
/// and its tail settled only what that subscription owed: a group read partway, never
/// delivered, or delivered and since evicted continues only through upstream, so the copy
/// stays while anyone reads it or a fill is in flight.
struct FinishedServe {
	serving: Option<track::Producer>,
	demand: track::Demand,
	dynamic: track::Requests,
	fetches: kio::Tasks<FillServeRun>,
	/// Fills spanning groups, each run on a subscription of its own.
	range_fills: RangeFills,
	/// Lite-07: the time starts readers wait on, which the copy can't place, and the
	/// priority they ask with, as its demand last said.
	asks: Vec<u64>,
	priority: i8,
	/// Each of those asked on a subscription of its own from that time, as a live copy probes
	/// them on its subscription, by time.
	probes: BTreeMap<u64, Recovery>,
	/// Where each probe's publisher started, by time, which places the readers waiting on
	/// it, while they still do.
	placed: BTreeMap<u64, Option<u64>>,
	closed: Transport,
}

impl FinishedServe {
	/// Ask upstream for each time start readers wait on that no probe asks yet, and place
	/// those readers once upstream said where it starts and its group is arriving. A probe
	/// that fails before saying fails only the readers waiting on its time, with upstream's
	/// error, as a failed FETCH fails only its fill's groups. `read` is whether anyone still
	/// reads the copy.
	fn probe(&mut self, serve: &TrackServe, read: bool, waiter: &kio::Waiter) -> Result<(), Error> {
		let Some(serving) = &mut self.serving else {
			return Ok(());
		};
		while let Poll::Ready(Ok(demand)) = serving.poll_subscription_changed(waiter) {
			(self.priority, self.asks) =
				demand.map_or((0, Vec::new()), |demand| (demand.policy().priority, demand.asks));
		}
		let asks = &self.asks;
		// Sorted, as the demand counts them by time: a copy's readers can wait on thousands.
		let asked = |time: &u64| asks.binary_search(time).is_ok();
		// A time nobody waits on any more is owed nothing.
		let before = self.placed.len();
		self.placed.retain(|time, _| asked(time));
		let mut moved = self.placed.len() != before;
		// Its readers placed or gone, a probe stays only while its group is still arriving to
		// someone reading the copy, which ending it would cut.
		self.probes.retain(|time, probe| {
			let keep = asked(time) || (read && probe.reading());
			if !keep {
				probe.end(crate::StreamError::Cancel);
			}
			keep
		});
		for &time in asks {
			if self.placed.contains_key(&time) || self.probes.contains_key(&time) {
				continue;
			}
			// `u64::MAX` is reserved past the last valid group key.
			if time.checked_add(1).is_none() {
				serving.refuse_time(time, Error::BoundsExceeded(crate::coding::BoundsExceeded));
				continue;
			}
			self.probes
				.insert(time, Recovery::probe(serve, serving, time, self.priority));
		}
		let mut done = Vec::new();
		for (&time, probe) in &mut self.probes {
			let refused = match probe.poll(waiter) {
				Poll::Ready(refused) => Some(refused?),
				Poll::Pending => None,
			};
			if asked(&time) && !self.placed.contains_key(&time) {
				match (probe.landed(), &refused) {
					(Some(start), _) => {
						self.placed.insert(time, start);
						moved = true;
					}
					// Its readers stop asking, so the time is asked again only for a later one.
					(None, Some(refused)) => {
						let err = refused
							.get(&time)
							.map_or(Error::Stream(crate::StreamError::NotFound), Refusal::error);
						tracing::debug!(track = %serve.name, time, %err, "time probe failed");
						serving.refuse_time(time, err);
					}
					(None, None) => {}
				}
			}
			if refused.is_some() {
				done.push(time);
			}
		}
		for time in done {
			self.probes.remove(&time);
		}
		// Replacing what the subscription last reported, whose ranges are over.
		if moved {
			serving.time_starts(self.placed.iter().map(|(&time, &start)| (time, start)));
		}
		Ok(())
	}

	/// Whole-group fills go on one-shot bounded SUBSCRIBEs (`RangeFills`). On lite-07, frame
	/// slices / flights go on `SubFillRun`. Older wires replay suffixes from frame zero.
	fn take_fill(&mut self, serve: &TrackServe, fill: track::FillGroups) {
		let Some(serving) = &self.serving else {
			return;
		};
		if whole_groups(&fill) || (!serve.subscriber.version.has_ranges() && replayable(&fill)) {
			self.range_fills.push(fill);
		} else if serve.subscriber.version.has_ranges() {
			let info = FetchInfo::Known(serving.info().clone());
			self.fetches.push(FillServeRun::new(serve.clone(), fill, info));
		} else {
			fill.refuse(Error::Stream(crate::StreamError::NotSupported));
		}
	}

	/// Ready once nobody reads the copy and no fill is in flight, or the session closed.
	fn poll(&mut self, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let Some(serving) = &self.serving else {
				return Poll::Ready(());
			};
			match self.dynamic.poll_requested_fill(waiter) {
				Poll::Ready(Ok(Some(fill))) => {
					self.take_fill(serve, fill);
					continue;
				}
				// Ended or aborted through another handle: nothing is left to serve.
				Poll::Ready(Ok(None) | Err(_)) => {
					self.serving = None;
					return Poll::Ready(());
				}
				Poll::Pending => {}
			}
			let _ = self.fetches.poll(waiter);
			let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
			// Recovery closes the session on a violation. Keep the copy until the
			// close below supplies its reason, even if a recovery failed locally.
			if let Err(err) = self.range_fills.poll(serve, serving, None, read, waiter) {
				tracing::debug!(%err,"finished track recovery ended");
			}
			if let Err(err) = self.probe(serve, read, waiter) {
				tracing::debug!(%err,"finished track probe ended");
			}
			if self.serving.is_none() {
				return Poll::Ready(());
			}
			// The groups it already holds stay readable, its clean end too once settled.
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				if let Some(serving) = self.serving.take() {
					serve.close_if_ending();
					let _ = serving.abort(Error::from_transport(err));
				}
				return Poll::Ready(());
			}
			if !self.fetches.is_empty() || !self.range_fills.is_empty() || !self.probes.is_empty() || read {
				return Poll::Pending;
			}
			// No linger: a new reader asks upstream afresh rather than reading this cache, which
			// no subscription keeps. A fetch made afterwards finds a cancelled copy, not a
			// dropped one.
			match self
				.serving
				.take()
				.expect("checked above")
				.abort_unwanted(Error::Stream(crate::StreamError::Cancel))
			{
				Ok(()) => {
					tracing::debug!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "finished track released");
					return Poll::Ready(());
				}
				Err(used) => self.serving = Some(used),
			}
		}
	}
}

/// Lite-05/06: the datagram track of a stream track's name, which the session adds to the
/// source once the track's TRACK_INFO arrives and routes the datagrams of the track's
/// subscription to. It adds no demand of its own, so a reader of either kind shares the
/// one upstream SUBSCRIBE. It ends as the track's serve does: finished with a finished
/// track, and otherwise with the error, or `Cancel` once nobody reads the stream track, so a
/// datagram reader left behind asks for the track again.
struct SharedDatagrams {
	subscriber: Subscriber,
	key: LegacyTarget,
	producer: Option<datagram::Producer>,
}

impl SharedDatagrams {
	/// The datagram track of `serve`'s name, unless its version carries none beside a
	/// stream track or the source already has one, such as a reader's request.
	fn new(serve: &TrackServe, info: &track::Info) -> Option<Self> {
		let version = serve.subscriber.version;
		if !version.has_datagrams() || version.has_datagram_tracks() {
			return None;
		}
		let info = datagram::Info::default()
			.with_timescale(info.timescale)
			.with_priority(info.priority);
		let producer = serve
			.source
			.as_ref()?
			.create_unlisted_datagrams(serve.name.as_str(), info)?;
		let key = serve.subscriber.legacy_target(&serve.name);
		key.tracks.lock().insert(
			key.name.clone(),
			DatagramEntry {
				producer: producer.clone(),
				timescale: info.timescale,
			},
		);
		Some(Self {
			subscriber: serve.subscriber.clone(),
			key,
			producer: Some(producer),
		})
	}
}

impl SharedDatagrams {
	/// Stop routing to the track and end it with `end`. A clean end waits for the datagrams
	/// received with it, see [`Subscriber::end_datagrams`].
	fn end(&mut self, end: Result<(), Error>) {
		let Some(producer) = self.producer.take() else {
			return;
		};
		let Err(err) = end else {
			self.subscriber
				.datagram_ends
				.lock()
				.shared
				.push((self.key.clone(), producer));
			return;
		};
		self.key.remove(&producer);
		producer.abort(err);
	}
}

impl Drop for SharedDatagrams {
	fn drop(&mut self) {
		// Dropped with its serve when the session dies.
		let err = self.subscriber.end_reason();
		self.end(Err(err));
	}
}

#[cfg_attr(
	target_pointer_width = "32",
	expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")
)]
enum TrackRunState {
	/// Lite05+ learns the track's immutable properties once, up front, via a
	/// TRACK stream. A SUBSCRIBE and any lite-07 fills go out alongside, rather
	/// than a round trip later: they need the info only to read what they receive.
	Info {
		request: Option<track::Request>,
		info: TrackInfoFetch,
		/// The SUBSCRIBE sent alongside, once anyone subscribes.
		pipelined: Option<Pipelined>,
		dynamic: track::Requests,
		fetches: kio::Tasks<FillServeRun>,
		/// Fills held until TRACK_INFO lands and the copy routes them: on lite-07, whole-group
		/// fills a pipelined SUBSCRIBE may absorb; before it, every fill, since an older wire
		/// asks them only on subscriptions of their own.
		pending_fills: Vec<track::FillGroups>,
		known: crate::util::Learning<track::Info>,
		/// Holds the session busy while the request waits on its TRACK_INFO.
		_working: crate::session::Working,
	},
	Serve(ServeLoop),
	/// Lite-05/06: the publisher finished the track, whose subscription keeps its stream until
	/// the datagram ends apply, see [`Subscriber::end_datagrams`].
	Ending {
		applied: kio::Consumer<()>,
		active: SubStream,
	},
	/// Preserve the completion FIN until the publisher acknowledges it. Lite-07 also reads
	/// on to the publisher's FIN in reply, so dropping our receive half never refuses it.
	Finish {
		/// `None` once the publisher acknowledged our FIN.
		writer: Option<crate::coding::Writer<crate::transport::boxed::SendStream, Version>>,
		reader: Option<crate::coding::Reader<crate::transport::boxed::RecvStream, Version>>,
		/// The subscription keeps the session busy until then.
		_working: crate::session::Working,
	},
	Done,
}

impl TrackServeRun {
	fn new(serve: TrackServe, request: track::Request) -> Self {
		let state = if serve.subscriber.version.has_track_stream() {
			TrackRunState::Info {
				// Registered before accepting: `accept` releases the request's own fetch gate,
				// and a cache-miss fetch queued in the gap would be drained as NotFound.
				dynamic: fill_handler(&serve, &request),
				request: Some(request),
				info: TrackInfoFetch::new(&serve),
				pipelined: None,
				fetches: kio::Tasks::new(),
				pending_fills: Vec::new(),
				known: crate::util::Learning::new(),
				_working: serve.subscriber.session.work().start(),
			}
		} else {
			// Older wires declare no publisher max age, and no timeline: their frames
			// arrive untimed.
			let info = track::Info::default().with_timescale(None).with_max_age(None);
			TrackRunState::Serve(ServeLoop::new(&serve, request, info))
		};
		let gate = serve.gate();
		Self {
			serve,
			state,
			gate,
			datagrams: None,
			finished: None,
		}
	}

	/// The session no longer allows the broadcast: end the track and cancel the
	/// upstream subscription and fetches, leaving the rest of the session alone.
	fn revoke(&mut self) {
		if let Some(datagrams) = &mut self.datagrams {
			datagrams.end(Err(Error::Stream(crate::StreamError::Unauthorized)));
		}
		self.revoke_finished();
		match std::mem::replace(&mut self.state, TrackRunState::Done) {
			TrackRunState::Info {
				request,
				pipelined,
				pending_fills,
				known,
				..
			} => {
				// Each fetch sent alongside resets itself as it drops, seeing the denial.
				known.resolve(Err(Error::Stream(crate::StreamError::Unauthorized)));
				for fill in pending_fills {
					fill.refuse(Error::Stream(crate::StreamError::Unauthorized));
				}
				if let Some(request) = request {
					request.reject(Error::Stream(crate::StreamError::Unauthorized));
				}
				// Reset like a live one.
				if let Some(pipelined) = pipelined {
					pipelined.abort(&self.serve, &Error::Stream(crate::StreamError::Unauthorized));
				}
			}
			TrackRunState::Serve(serve_loop) => {
				let _ = serve_loop
					.serving
					.abort(Error::Stream(crate::StreamError::Unauthorized));
				// Reset rather than finish, so the publisher reads a revocation instead of
				// a routine unsubscribe. A SUBSCRIBE still opening is on the wire too.
				if let Sub::Active(active) = serve_loop.sub {
					self.serve.subscriber.remove_subscribe(active.id);
					active
						.stream
						.writer
						.abort(&Error::Stream(crate::StreamError::Unauthorized));
				}
				if let ServeMode::Establish(establish) = serve_loop.mode {
					establish.abort(&Error::Stream(crate::StreamError::Unauthorized));
				}
				// Each fetch in flight resets itself as it drops, seeing the same denial.
			}
			TrackRunState::Ending { .. } | TrackRunState::Finish { .. } | TrackRunState::Done => {}
		}
	}

	/// The session no longer allows the broadcast: end the finished copy and its fetches.
	fn revoke_finished(&mut self) {
		tracing::info!(broadcast = %self.serve.subscriber.log_path(&self.serve.path), track = %self.serve.name, "subscription no longer authorized");
		// Each fetch in flight resets itself as it drops, seeing the denial.
		if let Some(serving) = self.finished.take().and_then(|finished| finished.serving) {
			let _ = serving.abort(Error::Stream(crate::StreamError::Unauthorized));
		}
	}
}

impl TrackServeRun {
	/// Finish our side of the subscription, `true` once it waits for the publisher to read it.
	fn finish_sub(&mut self, mut active: SubStream, finished: bool) -> bool {
		let version = self.serve.subscriber.version;
		// On lite-07, a clean FIN means "deliver what was requested and close when done", so
		// ending an unfinished subscription must abort it rather than FIN it.
		if !finished && version.keeps_subscribe_open() {
			active.stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
			active.stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
			return false;
		}
		// A FIN would cut short an update still waiting on credit: dropping the stream resets it
		// instead.
		if !active.stream.writer.is_flushed()
			|| active.stream.writer.finish().is_err()
			|| !finished
			|| !version.waits_for_subscriber_fin()
		{
			return false;
		}
		self.state = TrackRunState::Finish {
			writer: Some(active.stream.writer),
			reader: version.keeps_subscribe_open().then_some(active.stream.reader),
			_working: active._working,
		};
		true
	}

	/// Nobody wants the track anymore (the origin failed over, the reader left): stop
	/// waiting on a token or a peer that may never answer, which would otherwise hold
	/// this task, its TRACK stream, and the track for good. Dropping the fetch resets the
	/// stream. Ready once the request is released.
	fn poll_unwanted(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let TrackRunState::Info { request, .. } = &self.state else {
				return Poll::Pending;
			};
			let pending = request.as_ref().expect("request pending");
			ready!(crate::util::poll_unwanted(&mut pending.demand(), waiter));
			if pending.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) {
				if let TrackRunState::Info { pipelined, known, .. } =
					std::mem::replace(&mut self.state, TrackRunState::Done)
				{
					known.resolve(Err(Error::Stream(crate::StreamError::Cancel)));
					if let Some(pipelined) = pipelined {
						pipelined.abort(&self.serve, &Error::Stream(crate::StreamError::Cancel));
					}
				}
				return Poll::Ready(());
			}
			// Demand returned in the gap and won inside `reject_unwanted`: poll again so the
			// unused wait is armed for when it leaves.
		}
	}
}

impl kio::Task for TrackServeRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let run = self.poll_run(waiter);
		if let Some(finished) = &mut self.finished
			&& finished.poll(&self.serve, waiter).is_ready()
		{
			self.finished = None;
		}
		match self.finished {
			Some(_) => Poll::Pending,
			None => run,
		}
	}
}

impl TrackServeRun {
	fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Checked before the auth wait too, so an abandoned request never parks on a token.
		if self.poll_unwanted(waiter).is_ready() {
			return Poll::Ready(());
		}
		ready!(self.gate.poll_ready(waiter));
		// A finished track only waits for its FIN to be acknowledged: only its finished copy,
		// still serving fetches, is left to revoke. Nothing is on a closed session, whose grants
		// end with it: the session's end decides how its tracks end.
		let ended = matches!(self.state, TrackRunState::Ending { .. } | TrackRunState::Finish { .. });
		if (!ended || self.finished.is_some())
			&& self.gate.poll_denied(waiter).is_ready()
			&& self.serve.subscriber.session.poll_ending(waiter).is_pending()
		{
			if !ended {
				self.revoke();
				return Poll::Ready(());
			}
			self.revoke_finished();
		}
		loop {
			match &mut self.state {
				TrackRunState::Info {
					request,
					info,
					pipelined,
					dynamic,
					fetches,
					pending_fills,
					known,
					..
				} => {
					// Abandonment was checked at the top of this poll, arming its wait.
					let pending = request.as_mut().expect("request pending");
					// Demand that arrives before the info goes upstream with it, the TRACK
					// first. One that needs the info to say what it asks for waits for it.
					let mut started = Ok(());
					if pipelined.is_none()
						&& let Poll::Ready(Some(pref)) = pending.poll_subscription_changed(waiter)
					{
						started = self.serve.pipeline(pref).map(|subscribing| *pipelined = subscribing);
					}
					// A lite-07 fill needs nothing from TRACK_INFO to go out, only to read its answer.
					// It holds whole-group multi-group fills (so they go out as one bounded
					// SUBSCRIBE via RangeFills once TRACK_INFO lands) and single whole-group fills
					// when a pipelined SUBSCRIBE is already opening (so they deduplicate onto it).
					// An older wire's fills wait for the copy, which routes each.
					while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(waiter) {
						let ranged = self.serve.subscriber.version.has_ranges();
						if !ranged || (whole_groups(&fill) && (spans_groups(&fill) || pipelined.is_some())) {
							pending_fills.push(fill);
						} else {
							fetches.push(FillServeRun::new(self.serve.clone(), fill, known.later()));
						}
					}
					pending_fills.retain_mut(|fill| fill.poll_withdrawn(waiter).is_pending());
					// TRACK opens first: its SUBSCRIBE and any fetch that needs its answer wait
					// behind it in line for credit.
					let subscribed = pipelined
						.as_ref()
						.is_some_and(|subscribing| matches!(subscribing.state, PipelinedState::Open(_)));
					let fetched = info.poll_fetch(&self.serve, subscribed, waiter);
					let failed = match pipelined {
						Some(subscribing) => subscribing.poll(waiter),
						None => Poll::Pending,
					};
					let res = match (started, failed, fetched) {
						(Err(err), _, _) | (_, Poll::Ready(err), _) => Err(err.into()),
						(_, _, Poll::Ready(res)) => res,
						(_, _, Poll::Pending) => {
							let _ = fetches.poll(waiter);
							return Poll::Pending;
						}
					};
					let TrackRunState::Info {
						request,
						pipelined,
						dynamic,
						fetches,
						pending_fills,
						known,
						..
					} = std::mem::replace(&mut self.state, TrackRunState::Done)
					else {
						unreachable!()
					};
					let request = request.expect("request pending");
					match res {
						Ok((info, held)) => {
							// Before the accept, so a relay serving the track on sees it.
							self.datagrams = SharedDatagrams::new(&self.serve, &info);
							let mut serve_loop = ServeLoop::adopt(&self.serve, request, info.clone(), dynamic, fetches);
							serve_loop.held = Some(held);
							if let Some(pipelined) = pipelined {
								serve_loop.adopt_pipelined(&self.serve, pipelined);
							}
							for fill in pending_fills {
								serve_loop.take_fill(&self.serve, fill);
							}
							// Only once accepted: a fetch answered now caches into the accepted copy.
							known.resolve(Ok(info));
							self.state = TrackRunState::Serve(serve_loop);
						}
						Err(refusal) => {
							let err = refusal.error().clone();
							let broadcast = self.serve.subscriber.log_path(&self.serve.path);
							tracing::debug!(%broadcast, track = %self.serve.name, %err, "track info failed");
							// The fetches sent alongside fail with it, resetting their streams.
							known.resolve(Err(err.clone()));
							for fill in pending_fills {
								fill.refuse(err.clone());
							}
							drop(fetches);
							// Rejecting the request lets the origin retry (bounded) on
							// another source; waiting subscribers stall rather than error
							// meanwhile. The SUBSCRIBE sent alongside ends with it.
							if let Some(pipelined) = pipelined {
								pipelined.abort(&self.serve, &err);
							}
							self.serve.close_if_ending();
							request.refuse(refusal);
							return Poll::Ready(());
						}
					}
				}
				TrackRunState::Serve(serve_loop) => {
					let teardown = ready!(serve_loop.poll(&self.serve, waiter));
					let finished = matches!(teardown, ServeEnd::Finished);
					let TrackRunState::Serve(mut serve_loop) = std::mem::replace(&mut self.state, TrackRunState::Done)
					else {
						unreachable!()
					};

					match teardown {
						ServeEnd::Idle => match serve_loop
							.serving
							.abort_unwanted(Error::Stream(crate::StreamError::Cancel))
						{
							Ok(()) => {
								tracing::debug!(broadcast = %self.serve.subscriber.log_path(&self.serve.path), track = %self.serve.name, "track released (idle)");
							}
							Err(used) => {
								serve_loop.serving = used;
								self.state = TrackRunState::Serve(serve_loop);
								continue;
							}
						},
						ServeEnd::Finished => {
							// A lite-05 end may be inclusive, so it is declared only once the tail
							// drained. A copy that reached the group below it (or an end of 0) reads
							// it as exclusive, so a complete feed forwards the end it was given;
							// otherwise it ends just past the group named, which stays fetchable
							// upstream (one past an exclusive end answers as missing). A higher
							// group received ends the track at the highest instead.
							if self.serve.subscriber.version == Version::Lite05
								&& let Sub::Active(active) = &serve_loop.sub
								&& let Some(end) = &active.end
							{
								let reached = (serve_loop.serving.largest())
									.is_some_and(|largest| largest.group.saturating_add(1) >= end.group);
								let at = match end.group == 0 || reached {
									true => Some(end.group),
									false => end.group.checked_add(1),
								};
								if let Some(at) = at {
									let _ = serve_loop.serving.finish_at(Position::group(at));
								}
							}
							// Lite-07 declared the end already, which this leaves as it is.
							let _ = serve_loop.serving.finish_shared();
							// Before lite-05: nothing but the live subscription fills a group.
							if self.serve.subscriber.version.has_track_stream() {
								// The time starts readers waited on already, which the live loop saw.
								let (priority, asks) = (serve_loop.serving.subscription())
									.map_or((0, Vec::new()), |demand| (demand.policy().priority, demand.asks));
								self.finished = Some(Box::new(FinishedServe {
									serving: Some(serve_loop.serving),
									asks,
									priority,
									probes: Default::default(),
									placed: Default::default(),
									demand: serve_loop.demand,
									dynamic: serve_loop.dynamic,
									fetches: serve_loop.fetches,
									range_fills: serve_loop.range_fills.finish_feed(),
									closed: serve_loop.closed,
								}));
							}
							if let Some(datagrams) = &mut self.datagrams {
								datagrams.end(Ok(()));
							}
						}
						ServeEnd::GiveBack(err) => {
							if let Some(datagrams) = &mut self.datagrams {
								datagrams.end(Err(err.clone()));
							}
							self.serve.close_if_ending();
							let _ = serve_loop.serving.abort(err);
						}
					}
					// Nobody reads the stream track: a datagram reader left behind asks again.
					if let Some(datagrams) = &mut self.datagrams {
						datagrams.end(Err(Error::Stream(crate::StreamError::Cancel)));
					}

					if let ServeMode::Establish(establish) = serve_loop.mode {
						establish.abort(&Error::Stream(crate::StreamError::Cancel));
					}

					if let Sub::Active(active) = serve_loop.sub {
						let applied = match finished {
							true => self.serve.subscriber.finish_subscribe(active.id),
							false => {
								self.serve.subscriber.remove_subscribe(active.id);
								None
							}
						};
						// The subscription carries its name's datagrams, which end with it.
						if let Some(applied) = applied {
							self.state = TrackRunState::Ending { applied, active };
							continue;
						}
						if self.finish_sub(active, finished) {
							continue;
						}
					}

					return Poll::Ready(());
				}
				TrackRunState::Ending { applied, .. } => {
					ready!(applied.poll_closed(waiter));
					let TrackRunState::Ending { active, .. } = std::mem::replace(&mut self.state, TrackRunState::Done)
					else {
						unreachable!()
					};
					if self.finish_sub(active, true) {
						continue;
					}
					return Poll::Ready(());
				}
				TrackRunState::Finish { writer, reader, .. } => {
					// Responses after the tail settled change nothing: read past them, yielding
					// to the session's other tasks while a peer streams them.
					let mut budget = kio::coop::Budget::new(32);
					while let Some(stream) = reader
						&& let Poll::Ready(res) = stream.poll_recv::<lite::SubscribeResponse>(waiter)
					{
						match res {
							Recv::Message(_) => {}
							// The publisher's FIN in reply, or a reset: the stream is done.
							Recv::Ended | Recv::Reset(..) | Recv::Truncated(_) => {
								*reader = None;
								break;
							}
							// Malformed bytes are a protocol violation here as on any Subscribe
							// Stream, which closes the session; a reset or a FIN inside a message
							// is not.
							Recv::Malformed(err) => {
								protocol_violation(&self.serve.subscriber.session, err);
								*reader = None;
								break;
							}
						}
						ready!(budget.poll_yield(waiter));
					}
					if let Some(stream) = writer
						&& stream.poll_close(waiter).is_ready()
					{
						*writer = None;
					}
					if writer.is_some() || reader.is_some() {
						return Poll::Pending;
					}
					self.state = TrackRunState::Done;
				}
				TrackRunState::Done => return Poll::Ready(()),
			}
		}
	}
}

impl Drop for TrackServeRun {
	fn drop(&mut self) {
		// The last unsubscribe removes the map entry before the copy's last reader
		// leaves. End that copy too, after SubscriptionCleanup has settled active tails.
		let copy = match &self.state {
			TrackRunState::Serve(run) => Some(&run.serving),
			_ => self.finished.as_ref().and_then(|run| run.serving.as_ref()),
		};
		if let Some(copy) = copy {
			let end = self.serve.subscriber.ended.lock().clone();
			if let Some(err) = end {
				let _ = copy.clone().abort(err);
			}
			return;
		}
		// Still waiting on TRACK_INFO: the request has no copy for the driver's abort to
		// end. Reject with the session's error.
		let TrackRunState::Info {
			request,
			pipelined,
			known,
			..
		} = &mut self.state
		else {
			return;
		};
		let Some(request) = request.take() else {
			return;
		};
		let err = self.serve.subscriber.end_reason();
		known.resolve(Err(err.clone()));
		if let Some(pipelined) = pipelined.take() {
			pipelined.abort(&self.serve, &err);
		}
		self.serve.close_if_ending();
		request.reject(err);
	}
}

/// Opens a TRACK stream, reads the single TRACK_INFO, and maps it to the
/// model's [`track::Info`], handing back the stream to hold. Lite05+ only. Bails if the
/// session dies meanwhile.
struct TrackInfoFetch {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	validity: crate::model::broadcast::RequestValidity,
	session: Transport,
	// A dedicated close-watch handle for the read.
	closed: Transport,
	state: TrackInfoState,
}

#[kio::machine(self.state: TrackInfoState)]
impl TrackInfoFetch {
	fn new(serve: &TrackServe) -> Self {
		let session = serve.subscriber.session.clone();
		Self {
			open: Default::default(),
			validity: serve.validity.start(),
			closed: session.clone(),
			session,
			state: TrackInfoState::Start,
		}
	}

	fn poll_fetch(
		&mut self,
		serve: &TrackServe,
		subscribed: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<(track::Info, HeldTrack), track::Refusal>> {
		#[every_poll]
		if subscribed && matches!(self.state, TrackInfoState::Read(..) | TrackInfoState::Properties(..)) {
			// The request is on the wire: withdrawal leaves it to its answer, just like
			// the SUBSCRIBE sent alongside it. A replacement still invalidates that answer.
			self.validity.check_unanswered(waiter)?;
		} else {
			self.validity.check(waiter)?;
			if withdrawn(serve, waiter) {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable).into()));
			}
		}

		let mut stream: Stream<Transport, Version> =
			wait!(Open => Stream::poll_open(&self.session, &mut self.open, serve.subscriber.version, waiter))?
				.with_stats(serve.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Track)?;
		stream.writer.buffer(&lite::Track {
			identity: serve.identity.clone(),
			node: serve.node,
			broadcast: serve.path.clone(),
			track: serve.name.as_str().into(),
		})?;
		wait!(Send => stream.writer.poll_flush(waiter))?;

		let (ietf, info) = wait!(Read => {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err).into()));
			}
			match serve.subscriber.peer_setup.poll_ietf(waiter) {
				Poll::Ready(ietf) => stream.reader.poll_recv::<lite::TrackInfo>(waiter).map(|msg| msg.required(&serve.subscriber.session).map_err(track::Refusal::from)).map_ok(|info| (ietf, info)),
				Poll::Pending => Poll::Pending,
			}
		})?;

		// Publisher Max Age rides on the wire, so the local freshness
		// bound matches what the upstream advertises (relays re-serve with
		// the same bound). `broadcast` is left at its default here;
		// `track::Request::accept` stamps the track's real broadcast.
		let mut info: track::Info = track::Info::from(info);
		if !ietf {
			return Poll::Ready(Ok((info, HeldTrack(stream))));
		}

		// Reading the TRACK_PROPERTIES the `ietf` extension sends after TRACK_INFO.
		let properties = wait!(Properties => {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err).into()));
			}
			stream.reader.poll_recv::<lite::ietf::TrackProperties>(waiter).map(|msg| msg.required(&serve.subscriber.session))
		})?;
		// Refused as moq-transport ingress refuses it.
		if let Some(refusal) = properties.0.as_ref().and_then(|properties| properties.refused(&info)) {
			return Poll::Ready(Err(Error::from(refusal).into()));
		}
		info.properties = properties.0;
		Poll::Ready(Ok((info, HeldTrack(stream))))
	}
}

/// Ready once no group stream that beat `sub`'s accept still waits to be read: they arrived
/// before whatever ends the subscription, so they are delivered first.
fn poll_unparked(sub: &Sub, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<()> {
	let Sub::Active(active) = sub else {
		return Poll::Ready(());
	};
	match serve.subscriber.subscribes.lock().get(&active.id) {
		Some(TrackEntry {
			parked: Some(parked), ..
		}) => parked.poll_closed(waiter),
		_ => Poll::Ready(()),
	}
}

/// Whether the advertisement that minted `serve`'s source was withdrawn.
fn withdrawn(serve: &TrackServe, waiter: &kio::Waiter) -> bool {
	serve
		.route
		.as_ref()
		.is_some_and(|route| route.poll_closed(waiter).is_ready())
}

/// An answered TRACK stream, kept open as interest in the track: the publisher holds the
/// track for us until we FIN it, which dropping this does. Held until the SUBSCRIBE that
/// follows has its first response, or until nobody wants this copy, so demand never
/// lapses between the two streams at any hop.
struct HeldTrack(Stream<Transport, Version>);

impl Drop for HeldTrack {
	fn drop(&mut self) {
		let _ = self.0.writer.finish();
	}
}

/// The serve loop proper: owns this session's copy of the track (pumped into
/// the origin's logical track), driving the single upstream subscription
/// (opened lazily on the first downstream subscriber, canceled when the last
/// one leaves) concurrently with any number of one-shot fetches.
struct ServeLoop {
	/// This session's copy, accepted with the resolved info. The origin pumps
	/// it into the logical track; demand from the logical subscribers arrives
	/// through the producer's aggregate (including the resume floor after a source
	/// change).
	serving: track::Producer,
	/// Follows `serving`'s largest, to announce a wanted group once one lands below it.
	edge: track::Consumer,
	largest: Option<u64>,
	/// Watches `serving`'s subscribers, to release the copy once nobody reads it.
	demand: track::Demand,
	/// Serve on-demand fetches of uncached groups from this session.
	dynamic: track::Requests,
	sub: Sub,
	fetches: kio::Tasks<FillServeRun>,
	/// Fetches a pre-lite-05 upstream has no FETCH for, held for the live feed.
	feed_fetches: FeedFetches,
	/// Fills a lite-07 upstream serves through the subscription.
	range_fills: RangeFills,
	// A dedicated close-watch handle for the session-died arm.
	closed: Transport,
	// SUBSCRIBE_UPDATE only exists on Lite03+, so older peers can't carry a
	// preference change to an established subscription.
	supports_update: bool,
	mode: ServeMode,
	/// Asks where the live edge is while a live join waits on it; see [`EdgeProbe`].
	probe: Option<EdgeProbe>,
	/// Armed while nobody holds the copy: it stays, cache and all, for a returning
	/// reader until this fires.
	linger: crate::clock::Deadline,
	/// The TRACK stream that answered, until a SUBSCRIBE has a response or nobody holds
	/// the copy.
	held: Option<HeldTrack>,
	/// A demand or fill change that arrived while an update was still flushing, applied once
	/// that one is on the wire.
	deferred: bool,
	/// History groups the subscription is still delivering to their own readers when
	/// nothing asks for it any more: its cancel waits until each is final or owed to no
	/// reader, since it would cut them mid-stream.
	draining: Vec<group::Handle>,
	/// What [`ServeLoop::poll`] last passed to [`track::Producer::set_fed`].
	last_fed: FedState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FedState {
	Unset,
	None,
	All,
	Active,
}

enum ServeMode {
	/// Selecting the next event.
	Select,
	/// Driving an upstream SUBSCRIBE open. The demand arms wait meanwhile.
	/// Keep setup off the live track's task slot while it waits in Select.
	Establish(Box<Establish>),
	/// The publisher FINned once the track ended, as before lite-07, but QUIC does not order
	/// streams: keep the subscription routable until every owed group is accounted for. The
	/// grace bounds an unaccounted key. Lite-07 keeps serving
	/// instead, settling its tail in [`SubStream::finishing`].
	Tail {
		settle: Settle,
		/// The demand's end when the tail started, which bounds the groups owed.
		requested_end: Option<u64>,
	},
	/// The upstream subscription failed with `err`. Every group stream whose header arrived
	/// before it, parked on the accept or not, is read to its end first, as a group ends on
	/// its own stream's FIN or reset: then the track is given back.
	Failed {
		err: Error,
		/// The subscription's tail, whose readers say which streams are still being read.
		tail: kio::Consumer<Tail>,
	},
}

/// Fills nothing on the wire asks of the upstream (any fill before lite-05, and part of a
/// group on lite-05/06), held while the live subscription may still deliver their groups. A group the feed delivers lands in the cache, where the fill
/// answers it.
///
/// A fill waits on one group at a time, the next it still owes. Each verdict on that group
/// also settles, by run, every group of the fill the feed gave up on, so a fill a peer
/// made wide costs what the cache and ledger hold rather than its width.
///
/// There is at most one held entry per model fill, shared by its readers. Network readers
/// own request streams (bounded by their downstream transport's credit); local readers
/// own their demand. The last reader leaving wakes `poll` to release the fill, so holding
/// it adds state proportional to existing demand, not another allowance on this upstream.
struct FeedFetches {
	/// Each fill, by the group it waits on. Fills from different frames of one group, as
	/// readers at different positions in it ask, wait on that group together.
	held: BTreeMap<u64, Vec<HeldFetch>>,
	ready: kio::Shared<BTreeSet<u64>>,
	arrivals: Option<track::Arrivals>,
	/// Only gaps containing a held group arm the earliest fold.
	fold: crate::clock::Deadline,
	#[cfg(test)]
	polled: usize,
}

struct HeldFetch {
	fill: track::FillGroups,
	waiter: kio::Waiter,
	/// Not judged yet: what the feed already gave up on is settled at once.
	fresh: bool,
}

struct FetchWake {
	key: u64,
	ready: kio::Shared<BTreeSet<u64>>,
}

impl std::task::Wake for FetchWake {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}
	fn wake_by_ref(self: &Arc<Self>) {
		self.ready.lock().insert(self.key);
	}
}

impl FeedFetches {
	fn new(clock: &crate::clock::Deadlines) -> Self {
		Self {
			held: Default::default(),
			ready: Default::default(),
			arrivals: None,
			fold: crate::clock::Deadline::new(clock),
			#[cfg(test)]
			polled: 0,
		}
	}

	/// Hold `fill` for the live feed.
	fn push(&mut self, fill: track::FillGroups, feed: &track::Consumer) {
		let Some(arrivals) = feed.arrivals() else {
			fill.drop_groups(fill.start().group..fill.end());
			return;
		};
		if let Some(previous) = &self.arrivals {
			assert!(previous.same_channel(&arrivals), "held fetches belong to one track");
		} else {
			self.arrivals = Some(arrivals);
		}
		self.hold(fill, true);
	}

	/// Before lite-07 the subscription gave up `groups` as stale without the track recording
	/// it, as a whole-group fill's recovery answers them: each fill waiting on the feed for
	/// one of them, a frame slice that recovery does not serve, moves past it with Old.
	fn give_up_stale(&mut self, groups: &rangemap::RangeSet<u64>) {
		let keys: Vec<u64> = groups
			.iter()
			.flat_map(|run| self.held.range(run.clone()).map(|(key, _)| *key))
			.collect();
		for key in keys {
			for held in self.held.remove(&key).into_iter().flatten() {
				if held.fill.wanted() == Some(key) {
					held.fill.group(key).reject(Error::Stream(crate::StreamError::Old));
				}
				self.hold(held.fill, false);
			}
		}
	}

	/// Wait on the next group `fill` still owes, if any.
	fn hold(&mut self, fill: track::FillGroups, fresh: bool) {
		let Some(key) = fill.wanted() else {
			return;
		};
		let waiter = kio::Waiter::new(std::task::Waker::from(Arc::new(FetchWake {
			key,
			ready: self.ready.clone(),
		})));
		self.held
			.entry(key)
			.or_default()
			.push(HeldFetch { fill, waiter, fresh });
		self.ready.lock().insert(key);
	}

	fn poll(&mut self, sub: &Sub, now: crate::clock::Instant, waiter: &kio::Waiter) {
		let Sub::Active(_) = sub else {
			for held in std::mem::take(&mut self.held).into_values().flatten() {
				held.fill.drop_groups(held.fill.start().group..held.fill.end());
			}
			let mut ready = self.ready.lock();
			if !ready.is_empty() {
				ready.clear();
			}
			drop(ready);
			self.arrivals = None;
			self.fold.set(None);
			return;
		};
		let Some(arrivals) = &self.arrivals else {
			return;
		};
		// One shared read arms the batch for new gaps, without copying the ledger or
		// re-polling held groups whose verdict did not change.
		let arrivals = arrivals.poll(waiter);
		if arrivals.is_closed() {
			self.ready.lock().extend(self.held.keys().copied());
		}
		for (gap, at) in arrivals.folds() {
			if at <= now {
				let mut groups = self.held.range(gap).map(|(key, _)| *key);
				if let Some(first) = groups.next() {
					let mut ready = self.ready.lock();
					ready.insert(first);
					ready.extend(groups);
				}
			}
		}
		// Drained until seen empty, which alone registers `waiter`: a key readied after a take, as a
		// fill's waker fires on another thread, is taken here or wakes it.
		let mut ready = BTreeSet::new();
		while let Poll::Ready(mut more) = self.ready.poll(waiter, |ready| match ready.is_empty() {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}) {
			ready.append(&mut more);
		}
		let mut unused = Vec::new();
		let mut settled = Vec::new();
		for key in ready {
			let Some(group) = self.held.remove(&key) else {
				continue;
			};
			let mut waiting = Vec::new();
			for mut held in group {
				#[cfg(test)]
				{
					self.polled += 1;
				}
				if held.fill.poll_withdrawn(&held.waiter).is_ready() {
					unused.push(held.fill);
					continue;
				}
				let verdict = arrivals.poll_group(key, now, &held.waiter);
				if verdict.is_pending() && !held.fresh {
					waiting.push(held);
					continue;
				}
				let gone = arrivals.given_up(held.fill.start().group..held.fill.end(), now);
				if verdict.is_pending() && gone.is_empty() {
					held.fresh = false;
					waiting.push(held);
					continue;
				}
				// Never coming is a miss; a group given up keeps the error it was given up with.
				let decided = match verdict {
					Poll::Ready(res) => Some((key, res.err().unwrap_or(Error::Stream(crate::StreamError::NotFound)))),
					Poll::Pending => None,
				};
				settled.push((held.fill, decided, gone));
			}
			if !waiting.is_empty() {
				self.held.insert(key, waiting);
			}
		}
		let fold = arrivals
			.folds()
			.filter_map(|(gap, at)| self.held.range(gap).next().map(|_| at))
			.min();
		// Fills own track producers: answering or releasing one takes the track lock too.
		drop(arrivals);
		drop(unused);
		for (fill, decided, gone) in settled {
			// The group waited on is settled, so the fill moves past it: one landed without
			// the frames the fill starts from is no answer, and the cache serves what it has.
			// Answered before the bulk give-up, which knows no reason, so a drop's own error
			// reaches the fetch.
			if let Some((key, err)) = decided
				&& fill.wanted() == Some(key)
			{
				fill.group(key).reject(err);
			}
			for groups in gone.iter() {
				fill.drop_groups(groups.clone());
			}
			// Waits on the next group it owes, judged on the poll its readiness wakes.
			self.hold(fill, false);
		}
		self.fold.set(fold);
		let _ = self.fold.poll(waiter);
	}
}

impl ServeLoop {
	/// Serve a reader's or a fetch's `fill`:
	/// - On lite-07: whole-group fills ride the active subscription (or one-shot bounded
	///   SUBSCRIBE) via `range_fills`; frame slices / flights use one-shot SUBSCRIBE (`SubFillRun`).
	/// - On lite-05/06: whole groups and suffixes ride a subscription of their own via `range_fills`;
	///   frame slices and flights wait on the live feed, as there is no FETCH.
	/// - Before lite-05: wait on the live feed.
	fn take_fill(&mut self, serve: &TrackServe, fill: track::FillGroups) {
		if serve.subscriber.version.has_ranges() {
			let has_active_sub = !matches!(self.sub, Sub::None) || matches!(self.mode, ServeMode::Establish(_));
			let within_live = self
				.serving
				.largest()
				.is_some_and(|largest| fill.end() <= largest.group.saturating_add(1));
			if whole_groups(&fill) && (spans_groups(&fill) || (has_active_sub && within_live)) {
				self.range_fills.push(fill);
			} else {
				let info = FetchInfo::Known(self.serving.info().clone());
				self.fetches.push(FillServeRun::new(serve.clone(), fill, info));
			}
		} else if serve.subscriber.version.has_track_stream() && replayable(&fill) {
			self.range_fills.push(fill);
		} else {
			// Nothing on the wire asks for part of a group: wait for the live feed, which a
			// subscription arriving alongside may still be opening.
			self.feed_fetches.push(fill, &self.serving.consume());
		}
	}

	fn new(serve: &TrackServe, request: track::Request, info: track::Info) -> Self {
		// Register the fetch handler before accepting: `accept` releases the request's own
		// fetch gate, and a cache-miss fetch queued in the gap would be drained as NotFound.
		let dynamic = fill_handler(serve, &request);
		Self::adopt(serve, request, info, dynamic, kio::Tasks::new())
	}

	/// Accept `request` with `info`, serving fetches through `dynamic`, registered before the
	/// accept, and carrying on with the `fetches` already in flight.
	fn adopt(
		serve: &TrackServe,
		request: track::Request,
		info: track::Info,
		dynamic: track::Requests,
		fetches: kio::Tasks<FillServeRun>,
	) -> Self {
		// Lite-06+ resolves each subscription's start from its budget, so the floor
		// the SUBSCRIBE asks for is not where delivery begins until SUBSCRIBE_START says.
		let request = match serve.subscriber.version.resolves_start() {
			true => request.request_start(None),
			false => request,
		};
		// Marked received before any reader sees it, so none resolves an anchor this wire dropped,
		// nor reads the live edge from what lands before the upstream says where it is.
		let serving = request.stage(info);
		serving.received();
		if serve.subscriber.version.has_ranges() {
			serving.await_edge();
			serving.anchored();
			// Lite-07 names every start, so the copy waits for its wire rather than a grace.
			serving.proven();
			// Its ranges carry each live join and answer where each starts, which alone places
			// a reader's.
			serving.answers_joins();
		} else {
			serving.edge_from_groups();
			// The wire's publisher starts a time at the first group at or after it, so its
			// readers do too, rather than at an earlier group the copy happens to hold.
			serving.starts_at_keys();
		}
		if serve.subscriber.version.fills_from_start() {
			serving.fills_from_start();
		}
		let serving = serving.commit();
		Self {
			edge: serving.consume(),
			largest: None,
			demand: serving.demand(),
			serving,
			dynamic,
			sub: Sub::None,
			fetches,
			feed_fetches: FeedFetches::new(&serve.subscriber.runtime),
			range_fills: RangeFills::new(serve.subscriber.version, &serve.subscriber.runtime),
			closed: serve.subscriber.session.clone(),
			supports_update: !matches!(serve.subscriber.version, Version::Lite01 | Version::Lite02),
			mode: ServeMode::Select,
			probe: None,
			linger: crate::clock::Deadline::new(&serve.subscriber.runtime),
			held: None,
			deferred: false,
			draining: Vec::new(),
			last_fed: FedState::Unset,
		}
	}

	/// Resume the parked group streams into the accepted copy.
	fn unpark(&mut self, serve: &TrackServe) {
		if let Sub::Active(active) = &mut self.sub
			&& std::mem::take(&mut active.parked)
		{
			serve.accept_pipelined(active.id, &self.serving, narrowest(&active.live));
		}
	}

	/// Take over the SUBSCRIBE sent alongside the TRACK, now that its copy is accepted. Its
	/// demand counts as asked for, so only a change since goes out as an update.
	fn adopt_pipelined(&mut self, serve: &TrackServe, pipelined: Pipelined) {
		let floor = match &pipelined.state {
			PipelinedState::Opening(establish) => establish.subscription.start(),
			PipelinedState::Open(active) => active.requested,
		};
		serve.request_floor(&mut self.serving, floor);
		// The tail's grace waited on the max age the accepted copy now carries.
		let tail = match &pipelined.state {
			PipelinedState::Opening(establish) => &establish.tail,
			PipelinedState::Open(active) => &active.tail,
		};
		if let Ok(mut tail) = tail.write() {
			tail.follow(&self.serving, pipelined.pref.widest());
		}
		self.serving.seen_subscription(Some(pipelined.pref));
		if pipelined.backlog {
			self.serving.edge_past_backlog();
		}
		self.probe = pipelined.probe;
		match pipelined.state {
			PipelinedState::Opening(mut establish) => {
				establish.parked = true;
				self.mode = ServeMode::Establish(Box::new(establish));
			}
			PipelinedState::Open(mut active) => {
				active.parked = true;
				self.sub = Sub::Active(active);
			}
		}
	}

	/// Release a setup that no longer has demand, including the demand it acted on.
	fn abandon_setup(&mut self) {
		let ServeMode::Establish(est) = std::mem::replace(&mut self.mode, ServeMode::Select) else {
			unreachable!()
		};
		est.abort(&Error::Stream(crate::StreamError::Cancel));
		self.probe = None;
		self.serving.name_edge(None);
		self.held = None;
		self.serving.seen_subscription(None);
	}

	/// Whether applying `pref` cancels the subscription: neither the demand nor the fills ask
	/// for anything. A cancel sends no update, so it never waits for one to flush.
	fn cancels(&self, pref: &Option<Subscription>) -> bool {
		pref.is_none() && self.range_fills.ask.is_empty()
	}

	/// Whether the active subscription is still delivering an open history group owed to a
	/// reader, within the history the copy reached, which cancelling it would cut: such a
	/// read leaves the demand once the copy reached it, but waits on the stream already
	/// arriving. Only the group's own readers count, a cursor that admits it but has not
	/// picked it up yet included, so a reader elsewhere in the track never holds the
	/// subscription for it. Keeps those groups in `draining`. Costs the groups the cache
	/// holds in what the subscription feeds.
	fn drains(&mut self) -> bool {
		self.draining.clear();
		let Sub::Active(active) = &self.sub else {
			return false;
		};
		let Some(reached) = self.serving.reached_end() else {
			return false;
		};
		let fed = match active.fed() {
			track::Fed::All => std::iter::once(0..reached).collect(),
			track::Fed::Groups(fed) => fed,
		};
		for run in fed.overlapping(&(0..reached)) {
			(self.draining).extend(self.serving.owed_groups(run.start..run.end.min(reached)));
		}
		!self.draining.is_empty()
	}

	/// Apply a demand change: open, update, or cancel the upstream subscription.
	fn begin(&mut self, serve: &TrackServe, pref: Option<Subscription>) -> Result<(), Error> {
		// A read of history the copy already reached opens no feed: its fills answer it, which
		// lite-07 asks on a subscription's ranges whatever groups they span.
		let pref = pref.filter(|pref| !serve.subscriber.version.has_ranges() || !self.serving.reached(pref));
		if self.cancels(&pref) && self.drains() {
			return Ok(());
		}
		self.draining.clear();
		let needs_edge = pref.as_ref().is_some_and(Subscription::needs_edge);
		let policy = pref.as_ref().map(Subscription::policy).unwrap_or_default();
		match serve.begin_subscription(
			&mut self.serving,
			&mut self.sub,
			pref,
			&mut self.range_fills,
			self.supports_update,
		)? {
			Begin::Establish(est, probe) => {
				self.probe = probe;
				self.linger.set(None);
				// A fresh subscription may deliver what the last one would not.
				self.range_fills.forget_refused();
				self.mode = ServeMode::Establish(Box::new(est));
			}
			// A live join came after the feed.
			Begin::None if matches!(self.sub, Sub::Active(_)) => {
				if needs_edge && self.probe.is_none() && self.serving.in_backlog() {
					self.probe = Some(EdgeProbe::new(serve, policy));
				}
			}
			Begin::None => self.probe = None,
		}
		// A change held back for an update applies to the subscription that update was on, so
		// none outlives it: a fresh one asks for the demand as it is then.
		if matches!(self.sub, Sub::None) {
			self.deferred = false;
		}
		// A finished track's tail waits a fresh grace for what an update newly asked for,
		// rather than a deadline that may have passed while an earlier stream was read.
		if let Sub::Active(active) = &mut self.sub
			&& active.finishing.is_some()
		{
			let settle = Self::settle(serve, &self.serving, active);
			active.finishing = Some(settle);
		}
		Ok(())
	}

	/// Lite-07: record where one range starts, from a SUBSCRIBE_START, without yet publishing
	/// the full starts table to the track. Returns whether the range is still live. A range
	/// that follows the live edge is answered with where the edge is.
	fn record_start(&mut self, serve: &TrackServe, start: &lite::SubscribeStart) -> Result<bool, Error> {
		let Sub::Active(active) = &mut self.sub else {
			return Ok(false);
		};
		let id = start.id;
		let range = active.live.get(id).copied();
		if !active.live.assigned(id)
			|| active.starts.contains_key(&id)
			|| (start.largest == lite::Edge::Unknown && range.is_some_and(|range| range.follows_live()))
		{
			tracing::warn!(track = %serve.name, id, "unexpected subscribe start");
			return Err(protocol_violation(
				&serve.subscriber.session,
				"unexpected SUBSCRIBE_START",
			));
		}
		// One retired since is owed nothing.
		if range.is_none() {
			return Ok(false);
		}
		active.starts.insert(id, start.start);
		active.fed_dirty = true;
		let now = serve.subscriber.runtime.now();
		// A fill's range starting past where it asked skips groups it will not deliver.
		if let Some(groups) = active.fill_range(id) {
			let skipped = groups.start..start.start.unwrap_or(groups.end).clamp(groups.start, groups.end);
			// The tail uses each range's own START. Another range can still owe this prefix.
			self.range_fills.skip(groups, skipped);
		}
		// The tail judges what is owed again.
		if let Ok(mut tail) = active.tail.write() {
			tail.expire(now);
		}
		Ok(true)
	}

	/// Lite-07: apply to the copy what a burst of SUBSCRIBE_STARTs said once their ranges are
	/// recorded: where the live feed starts, the newest `largest` among them, and, when
	/// `moved`, where each live range starts.
	fn apply_starts(&mut self, serve: &TrackServe, largest: lite::Edge, moved: bool) -> Result<(), Error> {
		let Sub::Active(active) = &mut self.sub else {
			return Ok(());
		};
		// Where the live feed starts so far: the lowest start the demand's ranges report.
		let served = active.feed_start().and_then(|(start, _)| start);
		active.started = Some(served);
		// Before the copy goes live, since a reader's live join resolves only then: where the
		// publisher placed it, rather than at whichever group landed first.
		if moved {
			active.report_starts(&self.serving);
		}
		let (position, ended) = match largest {
			lite::Edge::Largest(largest) => {
				self.serving.report_edge(largest.position.group);
				(Some(largest.position), Some(largest.ended))
			}
			lite::Edge::Empty | lite::Edge::Unknown => (None, None),
		};
		// The copy goes live at the first answer saying where the live feed is, or at the first
		// answer at all when the demand never follows it; a later one only moves the edge above
		// and the largest below. An answer behind the copy's cache fails it.
		if active.demand.is_some() && !active.went_live {
			let follows = active
				.live
				.iter()
				.any(|(id, range)| active.feeds(id) && range.follows_live());
			match (largest, active.never_serves(position)) {
				(lite::Edge::Unknown, _) if follows => Ok(()),
				(lite::Edge::Unknown, _) => self.serving.set_live_ahead(None, None, served),
				(_, Some(largest)) => self.serving.set_live_ahead(Some(largest), ended, served),
				(_, None) => self.serving.set_live(position, ended, served),
			}
			.inspect_err(|err| tracing::warn!(track = %serve.name, %err, "subscribe start behind the cache"))?;
			active.went_live = largest != lite::Edge::Unknown || !follows;
		} else if let lite::Edge::Largest(largest) = largest {
			// Recorded whole, as going live did, so this copy's own answers forward it.
			self.serving.report_largest(largest.position, largest.ended);
		}
		// An answer saying where the live feed is, or that the track holds nothing, tells this
		// copy's own readers too, once what it said is recorded above: they would read an edge
		// known before then as an empty track.
		if largest != lite::Edge::Unknown {
			self.serving.answer_edge();
		}
		// Only a live fill's or probe's Range ID matters from here.
		let live = &active.live;
		active.fill_ids.retain(|id| live.get(*id).is_some());
		active.probe_ids.retain(|id| live.get(*id).is_some());
		active.fed_dirty = true;
		active.declare(&mut self.serving);
		Ok(())
	}

	/// Apply one response read from the upstream subscription.
	fn apply_response(&mut self, serve: &TrackServe, msg: lite::SubscribeResponse) -> Result<(), Error> {
		let Sub::Active(active) = &mut self.sub else {
			return Ok(());
		};
		match &msg {
			// SUBSCRIBE_END declares the track's exclusive final
			// key, which may arrive while trailing groups are
			// still in flight. Record it on this segment's producer so
			// consumers learn the boundary early; the tail then waits for
			// the groups below it.
			lite::SubscribeResponse::End(end) => {
				if active.end.is_some() {
					tracing::warn!(track = %serve.name, group = end.group, "duplicate subscribe finish");
					return Err(protocol_violation(&serve.subscriber.session, "duplicate SUBSCRIBE_END"));
				}
				// Lower groups may still be on the wire, behind a higher
				// one, so the end holds readers at a hole until it fills or
				// its grace passes. finish_at rejects a boundary at or below a group
				// already received. lite-05 specified an inclusive end,
				// and `@moq/net` 0.1.3 to 0.1.9 sent one, so there the
				// end is not set early, which would refuse a final group
				// still in flight: the FIN finishes the track. Later
				// drafts made it exclusive, so a contradicting end is the
				// publisher's violation.
				if serve.subscriber.version != Version::Lite05
					&& let Err(err) = self.serving.finish_at(Position::group(end.group))
				{
					tracing::warn!(track = %serve.name, group = end.group, %err, "subscribe end below a received group");
					return Err(protocol_violation(
						&serve.subscriber.session,
						"SUBSCRIBE_END below a received group",
					));
				}
				active.end = Some(end.clone());
				// Lite-07 keeps the stream open past it, so its tail starts now rather
				// than at a FIN, while demand and responses keep flowing.
				if serve.subscriber.version.keeps_subscribe_open() {
					let settle = Self::settle(serve, &self.serving, active);
					active.finishing = Some(settle);
				}
			}
			// Lite-07 answers each range on its own: where its delivery starts, and what the
			// publisher knows of the largest position.
			lite::SubscribeResponse::Start(start) if serve.subscriber.version.has_ranges() => {
				let moved = self.record_start(serve, start)?;
				self.apply_starts(serve, start.largest, moved)?;
			}
			// Before lite-07, SUBSCRIBE_START names where the one range's delivery starts, the
			// first group this feed serves: the publisher skipped everything below it (e.g. it
			// could not serve the requested frame). Record it as a drop signal, so a reader
			// waiting on a skipped group fails over instead of stalling on a live route.
			lite::SubscribeResponse::Start(start) => {
				let start = start.start;
				// An update may have retired the range already, whose start says nothing now, though
				// it still says where the SUBSCRIBE's demand was served from.
				if active.live.get(0).is_some() {
					active.starts.insert(0, start);
				}
				let now = serve.subscriber.runtime.now();
				let served = match active.fill_range(0) {
					Some(groups) => {
						let skipped = groups.start..start.unwrap_or(groups.end).clamp(groups.start, groups.end);
						if let Ok(mut tail) = active.tail.write() {
							tail.account(skipped.clone(), now);
						}
						self.range_fills.skip(groups, skipped);
						None
					}
					// A fill an update retired since says nothing of the live feed either, nor
					// does a probe.
					None if !active.feeds(0) => None,
					None => start,
				};
				active.started = Some(served);
				// Only a live fill's or probe's Range ID matters from here.
				let live = &active.live;
				active.fill_ids.retain(|id| live.get(*id).is_some());
				active.probe_ids.retain(|id| live.get(*id).is_some());
				active.fed_dirty = true;
				if active.demand.is_some()
					&& let Some(entry) = serve.subscriber.subscribes.lock().get_mut(&active.id)
				{
					entry.answered(served, None);
				}
				// A START describes the demand the SUBSCRIBE carried.
				// It applies only while the current start still matches
				// that demand (updates get no fresh START, so an update
				// that moved the start makes it stale, and one that
				// moved back restores it); elsewhere the
				// request-tracked floor stands rather than a guess.
				if active.start == active.requested && active.demand.is_some() {
					let _ = match (serve.subscriber.version.resolves_start(), served) {
						(true, Some(served)) => self.serving.start_resolved(served),
						_ => self.serving.start_at(served),
					};
				}
				// The groups the SUBSCRIBE asked for below it are not
				// waited for, whatever the demand asks later. One that
				// still arrives is delivered, so they are not dropped.
				if let Some(requested) = active.requested
					&& let Some(served) = served
					&& let Ok(mut tail) = active.tail.write()
				{
					tail.account(requested..served, serve.subscriber.runtime.now());
				}
			}
			// The publisher will never send these groups on this subscription, so each of the
			// three is accounted for without a stream, and is final on the subscription.
			//
			// A recovery may already be streaming the same key on another subscription.
			lite::SubscribeResponse::Drop(dropped) => {
				let groups = dropped.groups.clone();
				if groups.is_empty() {
					return Ok(());
				}
				let now = serve.subscriber.runtime.now();
				let version = serve.subscriber.version;
				if !version.has_track_stream() {
					if let Ok(mut tail) = active.tail.write() {
						tail.account(groups.clone(), now);
					}
					self.serving.give_up(groups, track::Hole::superseded());
					return Ok(());
				}
				let writers = active
					.tail
					.write()
					.map(|mut tail| tail.drop_groups(groups.clone(), now))
					.unwrap_or_default();
				if version.has_skip() {
					self.serving.drop_received(groups.clone(), writers);
					self.range_fills.refuse(groups, Refusal::Scoped);
					return Ok(());
				}
				track::Producer::abort_legacy(writers);
				if let Some(budget) = active.drop_budget {
					// Wider readers and independent fetches can still ask for these groups.
					self.serving
						.give_up(groups, track::Hole::stale(budget).capped(active.stale_cap));
				} else {
					// Unbounded feeds must settle ordered gaps without a recovery per gap.
					let owed = self.serving.fills_owe(groups.clone());
					for gap in owed.gaps(&groups) {
						self.serving.legacy_gap(gap);
					}
					self.feed_fetches.give_up_stale(&owed);
					self.range_fills.refuse(groups, Refusal::Stale);
				}
			}
			// Lite-07: starts never produced. A skip ends no reader, replaces any drop of the same
			// groups, and supersedes a copy that did not finish the group.
			lite::SubscribeResponse::Skip(skipped) => {
				let groups = skipped.groups.clone();
				if groups.is_empty() {
					return Ok(());
				}
				if let Ok(mut tail) = active.tail.write() {
					tail.account(groups.clone(), serve.subscriber.runtime.now());
				}
				// A fill owing them is answered: the source never had them.
				self.range_fills.refuse(groups.clone(), Refusal::Skipped);
				// A group that finished here was produced after all, so the skip contradicts it:
				// it keeps the group, and the session goes on, since the draft requires no more.
				let cached = self.serving.skip_received(groups.clone());
				if let Some(first) = cached.iter().next() {
					tracing::warn!(
						track = %serve.name,
						?groups,
						cached = first.start,
						"protocol error: SUBSCRIBE_SKIP names a group that finished; keeping the group"
					);
				}
			}
			// Lite-07 judged it stale, recorded under the max age the drop names it judged under.
			// A reader no wider settles on it; a wider one asks for the group on a request of its
			// own, since this subscription never delivers it. That holds for a group a fill asked for
			// too: its recovery ends with that fill's readers, and left unrecorded it would look owed
			// by the live feed to the readers after them. A key already skipped stays skipped, and one
			// whose group arrived keeps it.
			lite::SubscribeResponse::Old(old) => {
				let groups = old.groups.clone();
				if groups.is_empty() {
					return Ok(());
				}
				if let Ok(mut tail) = active.tail.write() {
					tail.account(groups.clone(), serve.subscriber.runtime.now());
				}
				self.serving
					.give_up(groups.clone(), track::Hole::stale(old.max_age).capped(active.stale_cap));
				self.range_fills.refuse(groups, Refusal::Stale);
			}
			// OK just resolves the range (the producer already orders
			// groups).
			lite::SubscribeResponse::Ok(_) => {
				tracing::debug!(track = %serve.name, ?msg, "subscribe response")
			}
		}
		Ok(())
	}

	/// Start waiting out `active`'s tail once the publisher ended the track. The effective
	/// max delay is the stopgap grace: the wrong clock (it bounds presentation-time drift),
	/// but it is how long the subscriber was willing to wait for a late group anyway.
	fn settle(serve: &TrackServe, serving: &track::Producer, active: &SubStream) -> Settle {
		let budget = serving.subscription().map(|sub| sub.widest());
		if let Ok(mut tail) = active.tail.write() {
			// Lite-05+ declared the end with SUBSCRIBE_END instead.
			if !serve.subscriber.version.has_track_stream() {
				tail.end();
			}
			tail.follow(serving, budget.unwrap_or_default());
			tail.expire(serve.subscriber.runtime.now());
		}
		Settle::new(&serve.subscriber.runtime, active.tail.consume())
	}

	/// Whether the tail of a lite-07 subscription the publisher finished has settled, so the
	/// copy can FIN it: every owed group accounted for, or the grace passed. An error once the
	/// tail lost the proof for what is owed, which no waiting settles.
	fn poll_finishing(&mut self, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Sub::Active(active) = &mut self.sub else {
			return Poll::Pending;
		};
		if active.finishing.is_none() {
			return Poll::Pending;
		}
		// Nothing says which groups are owed until SUBSCRIBE_START says where delivery starts,
		// so until then only the grace settles.
		let owed = match active.awaits_start() {
			true => None,
			false => active.owed(self.serving.subscription().and_then(|sub| sub.end())),
		};
		let Some(settle) = &mut active.finishing else {
			return Poll::Pending;
		};
		// The settle watches the tail, so a run it forgets wakes this.
		let mut lost = false;
		ready!(settle.poll(waiter, |tail, now| {
			lost = owed.as_ref().is_some_and(|owed| tail.lost(owed, now));
			lost || owed
				.as_ref()
				.is_some_and(|owed| owed.iter().all(|owed| tail.covers(owed.clone())))
		}));
		match lost {
			true => Poll::Ready(Err(lost_proof(serve))),
			false => Poll::Ready(Ok(())),
		}
	}

	fn poll(&mut self, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<ServeEnd> {
		// Immutable TRACK_INFO stays usable locally after withdrawal. Its wire hold
		// is only a bridge to SUBSCRIBE while this source is still advertised.
		if self.held.is_some() && withdrawn(serve, waiter) {
			self.held = None;
		}
		let mut budget = kio::coop::Budget::new(32);
		loop {
			// Only a subscription carrying demand feeds a copy, marked before its SUBSCRIBE goes
			// out, and only the groups its ranges cover. A bounded read's holes in history no
			// subscription feeds are misses its fills answer at once, so a read of history the
			// copy reached never subscribes upstream, while a cold copy's read waits for the
			// subscription it asks for. One still opening may feed any group.
			match (&self.mode, &mut self.sub) {
				(ServeMode::Establish(est), _) if est.demand.is_some() => {
					if self.last_fed != FedState::All {
						self.serving.set_fed(track::Fed::All);
						self.last_fed = FedState::All;
					}
				}
				(ServeMode::Establish(_), _) => {
					if self.last_fed != FedState::None {
						self.serving.set_fed(track::Fed::none());
						self.last_fed = FedState::None;
					}
				}
				(_, Sub::Active(active)) if active.demand.is_some() => {
					if self.last_fed != FedState::Active || active.fed_dirty {
						self.serving.set_fed(active.fed());
						active.fed_dirty = false;
						self.last_fed = FedState::Active;
					}
				}
				_ => {
					if self.last_fed != FedState::None {
						self.serving.set_fed(track::Fed::none());
						self.last_fed = FedState::None;
					}
				}
			}
			// Ahead of the subscription it is asked for, whose groups it judges.
			if let Some(probe) = &mut self.probe
				&& let Poll::Ready(newest) = probe.poll(waiter)
			{
				self.probe = None;
				self.serving.name_edge(newest);
			}
			match &mut self.mode {
				ServeMode::Establish(est) => {
					let _ = self.fetches.poll(waiter);
					let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
					match self
						.range_fills
						.poll(serve, &self.serving, Some(&est.tail), read, waiter)
					{
						Ok(changed) => est.fills_changed |= changed,
						Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
					}
					// TRACK requesters own a Resolving handle through metadata acceptance
					// until they attach a reader or cancel. That ownership is demand too,
					// so no observed-arrival history is needed to bridge the handoff.
					// Older wires obtain metadata on SUBSCRIBE itself.
					if serve.subscriber.version.has_track_stream()
						&& self.fetches.is_empty()
						&& self.range_fills.is_empty()
						&& !read
					{
						self.abandon_setup();
						continue;
					}
					let res = ready!(est.poll(waiter));
					let id = est.id;
					let fills_changed = est.fills_changed;
					self.mode = ServeMode::Select;
					match res {
						Ok(active) => {
							self.sub = Sub::Active(active);
							if fills_changed && let Err(err) = self.begin(serve, self.serving.subscription()) {
								return Poll::Ready(ServeEnd::GiveBack(err));
							}
						}
						Err(err) => {
							// Opening the upstream failed (usually the session dying): hand
							// the track back for another route to resume.
							serve.subscriber.remove_subscribe(id);
							return Poll::Ready(ServeEnd::GiveBack(err));
						}
					}
				}
				ServeMode::Failed { .. } => {
					// The accept counts each parked stream as read until its group settles, so
					// the wait below covers the ones it opens.
					self.unpark(serve);
					let ServeMode::Failed { tail, .. } = &self.mode else {
						unreachable!()
					};
					let drained = tail
						.poll(waiter, |tail| match tail.is_reading() {
							true => Poll::Pending,
							false => Poll::Ready(()),
						})
						.is_ready();
					let _ = self.fetches.poll(waiter);
					self.feed_fetches
						.poll(&self.sub, serve.subscriber.runtime.now(), waiter);
					if !drained {
						// The groups are drained only for a reader: once nobody holds the
						// copy, a stream the publisher never finishes must not hold it.
						if self.fetches.is_empty()
							&& self.range_fills.is_empty()
							&& crate::util::poll_unwanted(&mut self.demand, waiter).is_ready()
						{
							return Poll::Ready(ServeEnd::Idle);
						}
						return Poll::Pending;
					}
					let ServeMode::Failed { err, .. } = std::mem::replace(&mut self.mode, ServeMode::Select) else {
						unreachable!()
					};
					return Poll::Ready(ServeEnd::GiveBack(err));
				}
				ServeMode::Tail { .. } => {
					// A reader's miss is history the tail does not settle, such as a group the copy
					// evicted, so it goes upstream. Before lite-07 it goes on a subscription of its
					// own, which the finished copy takes over. Lite-07's would ride this subscription,
					// which the publisher already ended, so it waits for the finished copy.
					if !serve.subscriber.version.has_ranges() {
						match self.dynamic.poll_requested_fill(waiter) {
							Poll::Ready(Ok(Some(fill))) => {
								self.take_fill(serve, fill);
								continue;
							}
							Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
							Poll::Ready(Ok(None)) => return Poll::Ready(ServeEnd::GiveBack(Error::Dropped)),
							Poll::Pending => {}
						}
					}
					let ServeMode::Tail { settle, requested_end } = &mut self.mode else {
						unreachable!()
					};
					// The tail waits for groups, parked ones included.
					if let Sub::Active(active) = &mut self.sub
						&& std::mem::take(&mut active.parked)
					{
						serve.accept_pipelined(active.id, &self.serving, narrowest(&active.live));
					}
					let owed = match &self.sub {
						Sub::Active(active) => active.owed(*requested_end),
						Sub::None => None,
					};
					let _ = self.fetches.poll(waiter);
					self.feed_fetches
						.poll(&self.sub, serve.subscriber.runtime.now(), waiter);
					// Before lite-07 each run is recovered on a subscription of its own, which
					// outlives this one: nothing here changes with it.
					let accounted = match &self.sub {
						Sub::Active(active) => Some(active.tail.clone()),
						Sub::None => None,
					};
					let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
					if let Err(err) = self
						.range_fills
						.poll(serve, &self.serving, accounted.as_ref(), read, waiter)
					{
						return Poll::Ready(ServeEnd::GiveBack(err));
					}
					// The original feed ends with its tail. A separate recovery carries on
					// in FinishedServe, even if its reader is still waiting for it.
					let mut lost = false;
					if settle
						.poll(waiter, |tail, now| {
							lost = owed.as_ref().is_some_and(|owed| tail.lost(owed, now));
							lost || owed
								.as_ref()
								.is_some_and(|owed| owed.iter().all(|owed| tail.covers(owed.clone())))
						})
						.is_ready()
					{
						return Poll::Ready(match lost {
							true => ServeEnd::GiveBack(lost_proof(serve)),
							false => ServeEnd::Finished,
						});
					}

					if self.fetches.is_empty()
						&& self.range_fills.is_empty()
						&& crate::util::poll_unwanted(&mut self.demand, waiter).is_ready()
					{
						return Poll::Ready(ServeEnd::Idle);
					}
					// The tail is still unsettled, so a session that dies now cuts the track
					// off, even one the publisher ended: the abort ends readers cleanly only
					// once the declared end settled. Before lite-05 the FIN is that end, as in
					// `SubscriptionCleanup`.
					if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
						if poll_unparked(&self.sub, serve, waiter).is_pending() {
							return Poll::Pending;
						}
						if !serve.subscriber.version.has_track_stream() {
							let _ = self.serving.finish_shared();
						}
						return Poll::Ready(ServeEnd::GiveBack(Error::from_transport(err)));
					}
					return Poll::Pending;
				}
				ServeMode::Select => {
					// A SUBSCRIBE still unanswered once another identity takes the path may have
					// resolved it: refuse it. A withdrawal alone leaves it to its answer. Checked
					// before reading the stream, so an answer that only arrived alongside the
					// replacement cannot claim it, and before the flush, so an update parked on
					// flow control cannot hold the refusal back.
					if let Sub::Active(active) = &self.sub
						&& let Some(validity) = &active.unanswered
						&& let Err(err) = validity.check_unanswered(waiter)
					{
						tracing::debug!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "unanswered subscribe refused: identity replaced");
						return Poll::Ready(ServeEnd::GiveBack(err));
					}

					// Deliver any buffered SUBSCRIBE_UPDATE. One the publisher has no credit for yet
					// holds back the next demand change, so withholding credit costs one update's
					// buffer, but nothing else waits on it: a publisher blocked writing responses
					// while it reads none of ours needs them read.
					let flushing = match &mut self.sub {
						Sub::Active(active) => match active.stream.writer.poll_flush(waiter) {
							Poll::Ready(Ok(())) => false,
							// The publisher stopped reading, as it does once it finishes the
							// track. The update is dropped, and the responses decide how the
							// subscription ends: cleanly at the FIN, or with a reset's error.
							Poll::Ready(Err(err)) => {
								tracing::debug!(track = %serve.name, %err, "subscribe update dropped");
								false
							}
							Poll::Pending => true,
						},
						Sub::None => false,
					};
					if !flushing && std::mem::take(&mut self.deferred) {
						// Acted on whole, so the change it folded in is not reported again.
						let pref = self.serving.subscription();
						self.serving.seen_subscription(pref.clone());
						if let Err(err) = self.begin(serve, pref) {
							return Poll::Ready(ServeEnd::GiveBack(err));
						}
						continue;
					}

					// Biased: demand first, then completions, then closures.

					// (1) Track demand: a fetch, a subscription change, or the origin
					// handing the track to another route.

					// A fill is bounded and serves readers already waiting, so serve it ahead of
					// subscription churn.
					match self.dynamic.poll_requested_fill(waiter) {
						Poll::Ready(Ok(Some(fill))) => {
							self.take_fill(serve, fill);
							continue;
						}
						// A live clone can abort the producer with a specific cause.
						Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
						Poll::Ready(Ok(None)) => return Poll::Ready(ServeEnd::GiveBack(Error::Dropped)),
						Poll::Pending => {}
					}
					match self.serving.poll_subscription_changed(waiter) {
						// Polled again until it parks, so a later change such as a cancel still wakes us.
						Poll::Ready(Ok(pref)) if flushing && !self.cancels(&pref) => {
							self.deferred = true;
							continue;
						}
						Poll::Ready(Ok(pref)) => {
							// Updating the upstream failed: hand the track back for another
							// route to resume.
							if let Err(err) = self.begin(serve, pref) {
								return Poll::Ready(ServeEnd::GiveBack(err));
							}
							continue;
						}
						Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
						Poll::Pending => {}
					}

					// The wanted group is subscription state: an update announces each new one
					// past our largest, and every later update restates it. Joins asking for
					// the same group coalesce into that one update.
					if serve.subscriber.version.has_refresh()
						&& let Sub::Active(active) = &mut self.sub
						&& !flushing
					{
						if self.largest.is_none() {
							while let Poll::Ready(Some(largest)) = self.edge.poll_largest(waiter) {
								self.largest = Some(largest.group);
							}
						}
						// A new request waits on the live joins out when it was first seen, so the
						// joiners read the cached group before the fresh one; later joins don't hold it.
						let newer = self.largest.and_then(|largest| {
							(self.demand.peek_asked(waiter))
								.filter(|&wanted| wanted > largest && active.wanted != Some(wanted))
						});
						// Each request keeps its own cutoff: a new one, or none, replaces the last.
						let held = match newer {
							Some(wanted) => {
								let held = match active.held {
									Some(held) if held.wanted == wanted => held,
									_ => HeldRefresh {
										wanted,
										before: active.live.next(),
									},
								};
								active.held = Some(held);
								active.joining(held.before)
							}
							None => {
								active.held = None;
								false
							}
						};
						// Asking marks the refresh sent, so ask only once an update can go out. Once
						// known, the edge is re-read only when a refresh is asked.
						if self.largest.is_some()
							&& !held && let Some(wanted) = self.demand.poll_asked(waiter)
							&& active.wanted != Some(wanted)
						{
							while let Poll::Ready(Some(largest)) = self.edge.poll_largest(&kio::Waiter::noop()) {
								self.largest = Some(largest.group);
							}
							if let Some(largest) = self.largest
								&& wanted > largest
							{
								active.wanted = Some(wanted);
								active.held = None;
								let ranges = active.live.unchanged();
								if let Err(err) = buffer_update(active, ranges) {
									return Poll::Ready(ServeEnd::GiveBack(err));
								}
								continue;
							}
						}
					}

					// A cancel waiting on the history groups still arriving goes once each is final
					// or owed to no reader.
					if !self.draining.is_empty() {
						(self.draining).retain(|group| group.poll_released(waiter).is_pending());
						if self.draining.is_empty() {
							let pref = self.serving.subscription();
							if let Err(err) = self.begin(serve, pref) {
								return Poll::Ready(ServeEnd::GiveBack(err));
							}
							continue;
						}
					}

					// (2) In-flight fetches; completions just retire. The demand is settled,
					// so a held fetch with no feed open is a miss.
					let _ = self.fetches.poll(waiter);
					self.feed_fetches
						.poll(&self.sub, serve.subscriber.runtime.now(), waiter);
					// A stream still arriving on a recovery is kept only for someone reading it.
					let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
					if !self.range_fills.is_idle() {
						// A fill asking for other groups changes the subscription.
						let accounted = match &self.sub {
							Sub::Active(active) => Some(active.tail.clone()),
							Sub::None => None,
						};
						let polled = self
							.range_fills
							.poll(serve, &self.serving, accounted.as_ref(), read, waiter);
						match polled {
							Ok(true) => {
								let pref = self.serving.subscription();
								if flushing && !self.cancels(&pref) {
									self.deferred = true;
								} else {
									if let Err(err) = self.begin(serve, pref) {
										return Poll::Ready(ServeEnd::GiveBack(err));
									}
									continue;
								}
							}
							Ok(false) => {}
							Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
						}
					}

					// Only the original feed's tail gates its FIN. FinishedServe keeps
					// servicing fills on separate subscriptions after it closes.
					match self.poll_finishing(serve, waiter) {
						Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
						Poll::Ready(Ok(())) => return Poll::Ready(ServeEnd::Finished),
						Poll::Pending => {}
					}

					// (3) Nobody holds this copy anymore. Its upstream subscription already
					// went with the last subscriber, so it lingers, cache and all, for a
					// reader or fetch that asks again soon, then is dropped. In-flight
					// fetches keep it alive: work already accepted still gets finished.
					if !read && self.fetches.is_empty() && self.range_fills.is_empty() {
						self.held = None;
						if self.linger.deadline().is_none() {
							let now = serve.subscriber.runtime.now();
							self.linger.set(now.checked_add(track::IDLE_LINGER));
						}
						// A reader returning restarts the countdown when it next leaves.
						if self.linger.poll(waiter).is_ready() {
							return Poll::Ready(ServeEnd::Idle);
						}
					} else if self.linger.deadline().is_some() {
						self.linger.set(None);
					}

					// (4) The upstream subscribe stream closed, or carried a START/END/DROP.
					// Partial message bytes persist in the reader's buffer across turns.
					if let Sub::Active(active) = &mut self.sub
						&& let Poll::Ready(res) = active.stream.reader.poll_recv::<lite::SubscribeResponse>(waiter)
					{
						// The publisher answered the SUBSCRIBE, so its demand stands on the
						// subscription now. A query still held once that subscription ends
						// stays local: nothing reopens the TRACK for it.
						self.held = None;
						active.unanswered = None;
						let mut next = Some(res);
						let mut repoll = false;
						while let Some(res) = next.take() {
							match res {
								Recv::Message(lite::SubscribeResponse::Start(first))
									if serve.subscriber.version.has_ranges() =>
								{
									repoll = true;
									let mut dirty = match self.record_start(serve, &first) {
										Ok(changed) => changed,
										Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
									};
									let mut largest = first.largest;
									// Drain the rest of the burst before applying it: applied in pieces,
									// each piece re-fits the demand, and an update sent between them
									// retires ranges whose answers are still unread. Each SUBSCRIBE_START
									// answers a Range ID this side assigned, at most once, so the drain
									// stops at that many rather than at the task budget.
									let mut left = match &self.sub {
										Sub::Active(active) => active.live.next(),
										Sub::None => 0,
									};
									while left > 0 {
										left -= 1;
										let Sub::Active(active) = &mut self.sub else {
											break;
										};
										match active.stream.reader.poll_recv::<lite::SubscribeResponse>(waiter) {
											Poll::Ready(Recv::Message(lite::SubscribeResponse::Start(start))) => {
												match self.record_start(serve, &start) {
													Ok(changed) => dirty |= changed,
													Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
												}
												largest = newer(largest, start.largest);
											}
											Poll::Ready(other) => {
												next = Some(other);
												break;
											}
											Poll::Pending => break,
										}
									}
									if let Err(err) = self.apply_starts(serve, largest, dirty) {
										return Poll::Ready(ServeEnd::GiveBack(err));
									}
									if next.is_none() {
										ready!(budget.poll_yield(waiter));
									}
								}
								Recv::Message(msg) => {
									let quiet = matches!(
										msg,
										lite::SubscribeResponse::Skip(_)
											| lite::SubscribeResponse::Drop(_)
											| lite::SubscribeResponse::Old(_)
									);
									if let Err(err) = self.apply_response(serve, msg) {
										return Poll::Ready(ServeEnd::GiveBack(err));
									}
									// Each pass re-polls the whole loop, so a peer streaming
									// responses must not hold the session's other tasks.
									ready!(budget.poll_yield(waiter));
									// When a drop/skip touched neither fills nor a finishing tail,
									// drain the next response directly instead of re-running the
									// whole select loop.
									if quiet
										&& self.range_fills.is_idle() && self.draining.is_empty()
										&& matches!(self.mode, ServeMode::Select)
										&& let Sub::Active(active) = &mut self.sub
										&& active.finishing.is_none()
									{
										if let Poll::Ready(more) =
											active.stream.reader.poll_recv::<lite::SubscribeResponse>(waiter)
										{
											next = Some(more);
										}
									} else {
										repoll = true;
									}
								}
								Recv::Ended => {
									repoll = true;
									let Sub::Active(active) = &mut self.sub else {
										break;
									};
									// The publisher ends the subscription only once it declared the
									// track's end: with SUBSCRIBE_END from lite-05, which lite-07
									// reads into the tail without a FIN.
									if serve.subscriber.version.has_track_stream() && active.end.is_none() {
										return Poll::Ready(ServeEnd::GiveBack(protocol_violation(
											&serve.subscriber.session,
											"missing SUBSCRIBE_END",
										)));
									}
									tracing::debug!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "subscribe complete");
									// Upstream FIN'd the subscription: the publisher only FINs
									// once the track's final key is known and every group
									// stream finished, so the logical track is over for good
									// (bounded demand alone never FINs; the publisher parks, since
									// a cap can be raised). Those streams can still be in flight,
									// so wait for the tail before finishing.
									self.mode = ServeMode::Tail {
										settle: Self::settle(serve, &self.serving, active),
										requested_end: self.serving.subscription().and_then(|sub| sub.end()),
									};
								}
								// Malformed bytes are a protocol violation, which closes the session at
								// once: draining the groups first would drop the close if every reader
								// left meanwhile. A reset gives up the subscription with its reason.
								Recv::Malformed(err) => {
									tracing::warn!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, %err, "subscribe error");
									return Poll::Ready(ServeEnd::GiveBack(protocol_violation(
										&serve.subscriber.session,
										err,
									)));
								}
								Recv::Reset(err, _) | Recv::Truncated(err) => {
									repoll = true;
									let Sub::Active(active) = &mut self.sub else {
										break;
									};
									if serve.subscriber.session.closing().is_local() {
										tracing::info!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "subscription closed");
									} else {
										tracing::warn!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, %err, "subscribe error");
									}
									self.mode = ServeMode::Failed {
										err,
										tail: active.tail.consume(),
									};
								}
							}
						}
						if let Poll::Ready(res) = self.poll_finishing(serve, waiter) {
							return Poll::Ready(match res {
								Ok(()) => ServeEnd::Finished,
								Err(err) => ServeEnd::GiveBack(err),
							});
						}
						if repoll {
							continue;
						}
					}

					// Every response that beat the accept is read.
					self.unpark(serve);

					// (5) The session died: hand the track back for another route, with
					// the session's error in case none takes it.
					if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
						if poll_unparked(&self.sub, serve, waiter).is_pending() {
							return Poll::Pending;
						}
						return Poll::Ready(ServeEnd::GiveBack(Error::from_transport(err)));
					}

					return Poll::Pending;
				}
			}
		}
	}
}

/// The track's info for a fetch: known, or still in the TRACK_INFO sent alongside it, which
/// the fetch's response waits for unread in the stream.
type FetchInfo = crate::util::Later<track::Info>;

/// Why the TRACK_INFO a fetch was sent alongside failed, once it has.
fn info_failed(info: &FetchInfo) -> Option<Error> {
	info.peek()?.err()
}

/// The handler serving `request`'s cache misses upstream. Only a wire with a request for part
/// of a group serves flights, so only it lets the cache shed a live group's taken frames for a
/// flight to bring back.
fn fill_handler(serve: &TrackServe, request: &track::Request) -> track::Requests {
	let requests = request.requests();
	match serve.subscriber.version.has_ranges() {
		true => requests.partial_groups(),
		false => requests,
	}
}

/// Whether `fill` asks for more than one whole group.
fn spans_groups(fill: &track::FillGroups) -> bool {
	let last = fill.end().saturating_sub(1);
	!fill.is_flight() && fill.start().frame == 0 && fill.start().group < last && fill.group(last).frame_end().is_none()
}

/// Whether `fill` asks for one or more whole groups (not a flight, frame slice, or mid-group
/// start), so it can union into an active SUBSCRIBE or ride `RangeFills`.
fn whole_groups(fill: &track::FillGroups) -> bool {
	fill.start().frame == 0 && replayable(fill)
}

/// A legacy range can deliver the whole group and let the cursor skip its prefix.
/// Flights and capped slices require a frame boundary on the wire.
fn replayable(fill: &track::FillGroups) -> bool {
	let last = fill.end().saturating_sub(1);
	!fill.is_flight() && fill.group(last).frame_end().is_none()
}

/// Serves one fill a group at a time, newest first for a descending reader, each with its
/// own [`SubFillRun`], until it is answered or nobody waits on it.
struct FillServeRun {
	serve: TrackServe,
	fill: track::FillGroups,
	info: FetchInfo,
	run: Option<(u64, SubFillRun)>,
	/// The group the last run answered.
	last: Option<u64>,
}

impl Drop for FillServeRun {
	fn drop(&mut self) {
		// The fetch went out before TRACK_INFO, which failed: that is the answer for every
		// group still owed, not a miss.
		if let Some(err) = info_failed(&self.info) {
			self.fill.refuse(err);
		}
	}
}

impl FillServeRun {
	fn new(serve: TrackServe, fill: track::FillGroups, info: FetchInfo) -> Self {
		debug_assert!(
			serve.subscriber.version.has_ranges(),
			"only lite-07 asks part of a group"
		);
		Self {
			serve,
			fill,
			info,
			run: None,
			last: None,
		}
	}
}

impl kio::Task for FillServeRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if let Some((key, run)) = &mut self.run {
				ready!(kio::Task::poll(run, waiter));
				self.last = Some(*key);
				self.run = None;
			}
			// Withdrawn: nobody waits on what is left, so it records nothing.
			if self.fill.poll_withdrawn(waiter).is_ready() {
				return Poll::Ready(());
			}
			// The next fetch waits for a reader to pick up the group the last one brought, so a
			// fill wider than the cache never evicts its own groups before they are read.
			ready!(self.fill.poll_paced(waiter));
			// Answered, the fill lives until its readers take what it holds for them.
			let Some(key) = self.fill.wanted() else {
				ready!(self.fill.poll_taken(waiter));
				return Poll::Ready(());
			};
			// Every run answers its group, so the same one coming back is a bug; ending the
			// fill names it dropped rather than fetching it forever.
			if self.last == Some(key) {
				debug_assert!(false, "fill group {key} left unanswered");
				return Poll::Ready(());
			}
			let run = SubFillRun::new(self.serve.clone(), self.fill.group(key), self.info.clone());
			self.run = Some((key, run));
		}
	}
}

/// Serves one group fill (frame slice, head fill, mid-group start, shed-frame flight, or
/// standalone pre-TRACK_INFO fetch) over a lite-07 one-shot bounded `SUBSCRIBE` + immediate `FIN`.
struct SubFillRun {
	open: crate::transport::open::Open,
	validity: crate::model::broadcast::RequestValidity,
	gate: crate::auth::Gate,
	serve: TrackServe,
	session: Transport,
	info: FetchInfo,
	group: u64,
	id: u64,
	tail: kio::Producer<Tail>,
	readers: track::FillReaders,
	state: SubFillState,
	_working: crate::session::Working,
}

enum SubFillState {
	Open {
		request: Option<track::GroupFill>,
	},
	Send {
		request: Option<track::GroupFill>,
		stream: Stream<Transport, Version>,
		frame_end: Option<u64>,
	},
	Active {
		/// Held only until TRACK_INFO lands and installs the FillTarget on TrackEntry.
		request: Option<track::GroupFill>,
		stream: Stream<Transport, Version>,
		frame_end: Option<u64>,
		started: bool,
		ended: bool,
	},
	Drain {
		/// Kept if SUBSCRIBE FIN landed before TRACK_INFO installed the FillTarget.
		request: Option<track::GroupFill>,
		frame_end: Option<u64>,
		settle: Box<Settle>,
	},
	Done,
}

impl SubFillRun {
	fn new(serve: TrackServe, request: track::GroupFill, info: FetchInfo) -> Self {
		let session = serve.subscriber.session.clone();
		let group = request.key();
		let readers = request.readers();
		let id = serve.subscriber.next_id.fetch_add(1, atomic::Ordering::Relaxed);
		let tail = kio::Producer::new(Tail::proven());
		let entry = TrackEntry::new(None, tail.clone());
		serve.subscriber.subscribes.lock().insert(id, entry);
		Self {
			open: Default::default(),
			validity: serve.validity.start(),
			gate: serve.gate(),
			serve,
			_working: session.work().start(),
			session,
			info,
			group,
			id,
			tail,
			readers,
			state: SubFillState::Open { request: Some(request) },
		}
	}

	/// Take any still-unaccepted `GroupFill` (from `state` or `TrackEntry`).
	fn take_unaccepted(&mut self) -> Option<track::GroupFill> {
		let from_state = match &mut self.state {
			SubFillState::Open { request }
			| SubFillState::Send { request, .. }
			| SubFillState::Active { request, .. }
			| SubFillState::Drain { request, .. } => request.take(),
			SubFillState::Done => None,
		};
		from_state.or_else(|| {
			self.serve
				.subscriber
				.subscribes
				.lock()
				.get_mut(&self.id)
				.and_then(TrackEntry::take_fill_request)
		})
	}

	/// Whether no group stream has accepted this fill yet.
	fn is_unaccepted(&self) -> bool {
		let held = matches!(
			&self.state,
			SubFillState::Open { request: Some(_) }
				| SubFillState::Send { request: Some(_), .. }
				| SubFillState::Active { request: Some(_), .. }
				| SubFillState::Drain { request: Some(_), .. }
		);
		held || self
			.serve
			.subscriber
			.subscribes
			.lock()
			.get(&self.id)
			.is_some_and(TrackEntry::fill_pending)
	}

	fn install_target(
		serve: &TrackServe,
		id: u64,
		request: track::GroupFill,
		info: track::Info,
		frame_end: Option<u64>,
	) {
		let version = serve.subscriber.version;
		let framing = lite::Framing::new(&info, version);
		if let Some(entry) = serve.subscriber.subscribes.lock().get_mut(&id) {
			entry.accept_fill(FillTarget {
				request: Some(request),
				info,
				framing,
				frame_end,
			});
		}
	}

	fn finish_err(&mut self, err: Error) {
		let req = self.take_unaccepted();
		self.serve.subscriber.remove_subscribe(self.id);
		match std::mem::replace(&mut self.state, SubFillState::Done) {
			SubFillState::Send { mut stream, .. } => {
				stream.writer.abort(&err);
				stream.reader.abort(&err);
			}
			SubFillState::Active { mut stream, .. } => {
				stream.reader.abort(&err);
			}
			SubFillState::Open { .. } | SubFillState::Drain { .. } | SubFillState::Done => {}
		}
		if let Some(req) = req {
			req.reject(err);
		}
	}
}

impl Drop for SubFillRun {
	fn drop(&mut self) {
		if matches!(self.state, SubFillState::Done) {
			return;
		}
		let auth = &self.serve.subscriber.auth;
		let direction = crate::auth::Direction::Subscribe;
		let path = self.serve.path.as_str();
		let allowed = match self.serve.route {
			Some(_) => auth.allows(direction, path),
			None => auth.within_limit(direction, path),
		};
		let err = match allowed {
			false => Some(Error::Stream(crate::StreamError::Unauthorized)),
			true => info_failed(&self.info),
		};
		let req = self.take_unaccepted();
		self.serve.subscriber.remove_subscribe(self.id);
		let abort = err.as_ref().unwrap_or(&Error::Stream(crate::StreamError::Cancel));
		match std::mem::replace(&mut self.state, SubFillState::Done) {
			SubFillState::Send { mut stream, .. } => {
				stream.writer.abort(abort);
				stream.reader.abort(abort);
			}
			SubFillState::Active { mut stream, .. } => {
				stream.reader.abort(abort);
			}
			SubFillState::Open { .. } | SubFillState::Drain { .. } | SubFillState::Done => {}
		}
		if let (Some(req), Some(err)) = (req, err) {
			req.reject(err);
		}
	}
}

impl kio::Task for SubFillRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if matches!(self.state, SubFillState::Open { .. } | SubFillState::Send { .. })
			&& let Err(err) = self.validity.check(waiter)
		{
			self.finish_err(err);
			return Poll::Ready(());
		}
		loop {
			// If every caller left before any group stream accepted the fill, cancel upstream.
			if !matches!(self.state, SubFillState::Done)
				&& self.is_unaccepted()
				&& self.readers.poll_unwanted(waiter).is_ready()
			{
				tracing::debug!(track = %self.serve.name, group = self.group, "subscribe fill abandoned");
				self.serve.subscriber.remove_subscribe(self.id);
				match std::mem::replace(&mut self.state, SubFillState::Done) {
					SubFillState::Send { mut stream, .. } => {
						stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
						stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					}
					SubFillState::Active { mut stream, .. } => {
						stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					}
					SubFillState::Open { .. } | SubFillState::Drain { .. } | SubFillState::Done => {}
				}
				return Poll::Ready(());
			}

			match &mut self.state {
				SubFillState::Open { request } => {
					ready!(self.gate.poll_ready(waiter));
					let mut stream = match ready!(Stream::poll_open(
						&self.session,
						&mut self.open,
						self.serve.subscriber.version,
						waiter
					)) {
						Ok(stream) => stream,
						Err(err) => {
							tracing::warn!(track = %self.serve.name, %err, "subscribe fill stream open failed");
							self.finish_err(err);
							return Poll::Ready(());
						}
					};
					let request = request.take().expect("request pending");
					let known = self.info.peek().and_then(Result::ok);
					let plain = known.as_ref().is_some_and(|info| !info.compressed());
					let frame_start = if plain { request.frame_start() } else { 0 };
					let frame_end = if plain { request.frame_end() } else { None };
					let end_pos = match frame_end {
						Some(end) => Position {
							group: self.group,
							frame: end,
						},
						None => match self.group.checked_add(1) {
							Some(next) => Position::group(next),
							None => {
								let err = Error::from(crate::coding::BoundsExceeded);
								stream.writer.abort(&err);
								self.serve.subscriber.remove_subscribe(self.id);
								request.reject(err);
								self.state = SubFillState::Done;
								return Poll::Ready(());
							}
						},
					};
					let msg = lite::Subscribe {
						identity: self.serve.identity.clone(),
						node: self.serve.node,
						id: self.id,
						broadcast: self.serve.path.clone(),
						track: self.serve.name.as_str().into(),
						priority: request.priority(),
						max_delay: None,
						// Lite-07 reads the policy off each range alone.
						ranges: vec![
							lite::Range {
								start: Some(lite::Anchor::Absolute(Position {
									group: self.group,
									frame: frame_start,
								})),
								end: Some(lite::Anchor::Absolute(end_pos)),
								..lite::Range::OPEN
							}
							.with_policy(lite::Policy {
								priority: request.priority(),
								order: crate::track::Order::Ascending,
							}),
						],
						order: crate::track::Order::Ascending,
						meta: self.serve.meta,
					};
					tracing::debug!(
						broadcast = %self.serve.subscriber.log_path(&self.serve.path),
						track = %self.serve.name,
						group = self.group,
						frame_start,
						?frame_end,
						id = self.id,
						"one-shot subscribe fill started"
					);
					stream = stream.with_stats(self.serve.subscriber.origin.stats());
					let buffered = stream
						.writer
						.buffer(&lite::ControlType::Subscribe)
						.and_then(|()| stream.writer.buffer(&msg));
					if let Err(err) = buffered {
						stream.writer.abort(&err);
						self.serve.subscriber.remove_subscribe(self.id);
						request.reject(err);
						self.state = SubFillState::Done;
						return Poll::Ready(());
					}
					let held = match known {
						Some(info) => {
							Self::install_target(&self.serve, self.id, request, info, frame_end);
							None
						}
						None => Some(request),
					};
					self.state = SubFillState::Send {
						request: held,
						stream,
						frame_end,
					};
				}
				SubFillState::Send { stream, .. } => {
					if let Err(err) = ready!(stream.writer.poll_flush(waiter)) {
						self.finish_err(err);
						return Poll::Ready(());
					}
					if let Err(err) = stream.writer.finish() {
						self.finish_err(err);
						return Poll::Ready(());
					}
					let SubFillState::Send {
						request,
						stream,
						frame_end,
					} = std::mem::replace(&mut self.state, SubFillState::Done)
					else {
						unreachable!()
					};
					self.state = SubFillState::Active {
						request,
						stream,
						frame_end,
						started: false,
						ended: false,
					};
				}
				SubFillState::Active {
					request,
					stream,
					frame_end,
					started,
					ended,
				} => {
					if request.is_some()
						&& let Poll::Ready(res) = self.info.poll(waiter)
					{
						match res {
							Ok(info) => {
								let req = request.take().expect("checked");
								let fe = *frame_end;
								Self::install_target(&self.serve, self.id, req, info, fe);
							}
							Err(err) => {
								self.finish_err(err);
								return Poll::Ready(());
							}
						}
					}
					let res = ready!(stream.reader.poll_recv::<lite::SubscribeResponse>(waiter));
					let version = self.serve.subscriber.version;
					let key = self.group;
					let now = self.serve.subscriber.runtime.now();
					match res {
						Recv::Message(lite::SubscribeResponse::Start(start)) if !*started && start.id == 0 => {
							*started = true;
							// FIN supplies NotFound only if no explicit verdict follows START.
							if start.start.is_none_or(|s| s > key)
								&& let Ok(mut tail) = self.tail.write()
							{
								tail.account(key..key.saturating_add(1), now);
							}
						}
						// A lite-07 drop answers this request alone: it will not deliver the groups,
						// which a later request may still get.
						Recv::Message(lite::SubscribeResponse::Drop(dropped)) if version.has_skip() => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(dropped.groups.clone(), now);
							}
							if dropped.groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.drop_groups(dropped.groups);
							}
						}
						// Before lite-07, a drop only ever named staleness, without a Max Age.
						Recv::Message(lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups })) => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(groups.clone(), now);
							}
							if groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.reject(Error::Stream(crate::StreamError::Old));
							}
						}
						Recv::Message(lite::SubscribeResponse::Old(old)) => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(old.groups.clone(), now);
							}
							if old.groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.reject_old(old.max_age);
							}
						}
						Recv::Message(lite::SubscribeResponse::Skip(skipped)) => {
							if let Ok(mut tail) = self.tail.write() {
								tail.account(skipped.groups.clone(), now);
							}
							if skipped.groups.contains(&key)
								&& let Some(req) = self.take_unaccepted()
							{
								req.skip();
							}
						}
						Recv::Message(lite::SubscribeResponse::End(end)) if !*ended => {
							*ended = true;
							if end.group <= key {
								if let Ok(mut tail) = self.tail.write() {
									tail.account(key..key.saturating_add(1), now);
								}
								if let Some(req) = self.take_unaccepted() {
									req.reject(Error::Stream(crate::StreamError::NotFound));
								}
							}
						}
						Recv::Message(lite::SubscribeResponse::Ok(_)) => {}
						Recv::Message(msg) => {
							tracing::warn!(?msg, "unexpected subscribe fill response");
							self.finish_err(protocol_violation(
								&self.serve.subscriber.session,
								"unexpected subscribe fill response",
							));
							return Poll::Ready(());
						}
						Recv::Ended => {
							let settled = {
								let tail = self.tail.read();
								tail.covers(key..key.saturating_add(1)) && !tail.is_reading()
							};
							if settled {
								if let Some(req) = self.take_unaccepted() {
									req.reject(Error::Stream(crate::StreamError::NotFound));
								}
								self.serve.subscriber.remove_subscribe(self.id);
								self.state = SubFillState::Done;
								return Poll::Ready(());
							}
							let request = request.take();
							let frame_end = *frame_end;
							self.state = SubFillState::Drain {
								request,
								frame_end,
								settle: Box::new(Settle::new(&self.serve.subscriber.runtime, self.tail.consume())),
							};
						}
						Recv::Malformed(err) => {
							tracing::warn!(%err, "malformed subscribe fill response");
							self.finish_err(protocol_violation(&self.serve.subscriber.session, err));
							return Poll::Ready(());
						}
						Recv::Reset(err, _) | Recv::Truncated(err) => {
							self.finish_err(err);
							return Poll::Ready(());
						}
					}
				}
				SubFillState::Drain {
					request,
					frame_end,
					settle,
				} => {
					if request.is_some()
						&& let Poll::Ready(res) = self.info.poll(waiter)
					{
						match res {
							Ok(info) => {
								let req = request.take().expect("checked");
								let fe = *frame_end;
								Self::install_target(&self.serve, self.id, req, info, fe);
							}
							Err(err) => {
								self.finish_err(err);
								return Poll::Ready(());
							}
						}
					}
					let key = self.group;
					ready!(settle.poll(waiter, |tail, _| tail.covers(key..key.saturating_add(1))));
					if let Some(req) = self.take_unaccepted() {
						req.reject(Error::Stream(crate::StreamError::NotFound));
					}
					self.serve.subscriber.remove_subscribe(self.id);
					self.state = SubFillState::Done;
					return Poll::Ready(());
				}
				SubFillState::Done => return Poll::Ready(()),
			}
		}
	}
}
