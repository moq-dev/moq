//! Per-rung serving: just-in-time encoding of one output rendition.
//!
//! Nothing is encoded until someone asks, via the two demand paths moq-net
//! exposes on the output track:
//!
//! - A subscription reaching the live edge starts the shared source decode
//!   and a live encoder for this rung. Once the last such subscriber leaves,
//!   the encoder rides out any linger and finishes the open group for later
//!   readers unless it stalls. Retirement and shutdown cancel linger.
//!   Queries, fetches and past-only subscriptions never keep this loop live.
//! - A fetch of a specific group (`requested_fill`) fetches that same group
//!   from the source and transcodes just that group with a fresh encoder. A
//!   reader's time start fetches the source group containing that time, which
//!   may start below it. A fetch that starts mid-group (at a frame past the
//!   first) is refused: a fresh encode's frames are only
//!   valid after the head that same encode produced. A fetch every caller
//!   leaves before it is accepted is dropped, so a later one starts clean.
//!
//! Output groups keep the source keys. The output track takes the source
//! track's timescale, so each output group has its source group's key. A fetch for
//! an output group fetches that key from the source, and a player switching
//! renditions, the source's included, lands on the same content.

use moq_net::frame::Frame;
use std::collections::VecDeque;
use std::future::Future;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::VideoConfig;
use kio::clock::Instant;
use moq_mux::container::Container as _;
use tokio::sync::Semaphore;

use crate::Error;
use crate::catalog::Resolved;
use crate::feed::{Feed, Item};
use crate::warm;

/// Cap on transcode pipelines a single rung builds concurrently for on-demand
/// group fetches. Each pipeline holds a decoder + encoder session, and hardware
/// encoders expose only a few simultaneous sessions, so an unbounded fetch burst
/// (a rendition-switching player requesting many past groups at once) would
/// exhaust them and fail live viewers too. Global admission across rungs and
/// nodes is the fleet's concern; this is the local backstop.
const MAX_CONCURRENT_FETCHES: usize = 4;

/// Give an unwatched group a full encoder keyframe interval without a decoded
/// frame before giving up its tail. A long group making progress can finish.
pub(crate) const GROUP_STALL: Duration = Duration::from_secs(8);

/// A rung's retirement signal: the receiving half of a flag the transcoder sets
/// when the ladder no longer has room for this rung.
///
/// Active subscribers read out the open group on retirement. A rung lingering
/// without live demand stops immediately, even if its source is paused mid-group.
/// Only a source finish ends a rung for good (see [`serve`]).
/// A reader still wanting the track asks for it again, and the ladder refuses the
/// retired name with [`moq_net::StreamError::NotFound`], so a reader (an HLS
/// segment, say) answers it as missing rather than as a failure. One that already spent
/// its renewal since joining reads `Dropped` instead, and asking again gets the NotFound. The drop waits on
/// the fetches still in flight, so a group a consumer asked for before retirement
/// still reaches it.
///
/// The same one-shot flag also carries the source catalog's end and a rung's fetches draining.
#[derive(Clone)]
pub(crate) struct Retire(tokio::sync::watch::Receiver<bool>);

impl Retire {
	/// The two halves of one rung's signal.
	pub(crate) fn channel() -> (tokio::sync::watch::Sender<bool>, Self) {
		let (sender, receiver) = tokio::sync::watch::channel(false);
		(sender, Self(receiver))
	}

	pub(crate) fn from_sender(sender: &tokio::sync::watch::Sender<bool>) -> Self {
		Self(sender.subscribe())
	}

	/// Resolve once this rung is retired, immediately if it already was.
	pub(crate) async fn fired(&mut self) {
		// An error means the transcoder dropped the sending half, which only
		// happens on its way out: retire rather than park here forever.
		let _ = self.0.wait_for(|retired| *retired).await;
	}

	/// Whether it has fired.
	fn is_fired(&self) -> bool {
		*self.0.borrow()
	}
}

/// Everything a rung needs to build transcoding pipelines on demand.
#[derive(Clone)]
pub(crate) struct Rung<M: Media = Video> {
	pub media: M,
	/// How long to keep this session running after demand disappears.
	pub linger: Duration,
	/// The source media track's name, looked up per group fetch rather than held:
	/// a held track handle is interest in the source all the way to its publisher,
	/// and an idle rung has none.
	pub source: String,
	/// The shared live decode of the source, for the live path.
	pub feed: Feed<M::Source>,
	/// The source broadcast, to fetch from and to notice it closing while idle.
	pub broadcast: moq_net::broadcast::Consumer,
	/// The source track's timescale, which the output track takes so each output group has its
	/// source group's key.
	pub scale: moq_net::Timescale,
	/// Fires when the ladder resizes past this rung.
	pub retire: Retire,
	/// Fires once the source catalog has finished, shared by every rung of the ladder. An idle
	/// rung then ends rather than waiting on demand, and its fetches drain as on retirement,
	/// while a serving one carries on until its source track ends.
	pub ending: Retire,
}

/// The codec-specific work behind a rung. Demand, admission, skips, retirement and
/// locating historical groups are identical for the two media.
pub(crate) trait Media: Clone + Send + Sync + Sized + 'static {
	type Source: crate::feed::Source;
	type Session: Send;
	const PRIORITY: i8;
	fn sessions(&self) -> Option<&crate::Sessions>;
	/// The interval containing this key that only the cache can replay.
	fn sealed_span(&self, _key: u64) -> Option<Range<u64>> {
		None
	}
	fn start(&self, permit: Option<tokio::sync::OwnedSemaphorePermit>) -> Result<Self::Session, Error>;
	/// Let go of a session whose rung waits for demand again, keeping what the next one can reuse.
	fn park(session: Self::Session) -> impl Future<Output = ()> + Send {
		async move { drop(session) }
	}
	fn item(
		live: &mut Live<'_, Self>,
		item: Item<<Self::Source as crate::feed::Source>::Frame>,
	) -> impl Future<Output = Result<(), Error>> + Send;
	fn fetch(
		rung: &Rung<Self>,
		fill: &moq_net::track::FillGroups,
		source: &mut moq_net::group::Consumer,
		sequence: u64,
		output: &mut Writing,
	) -> impl Future<Output = Result<(), Error>> + Send;
}

/// A single period of live demand. Only a group in progress delays retirement.
pub(crate) struct Live<'a, M: Media> {
	pub rung: &'a Rung<M>,
	pub session: M::Session,
	pub producer: &'a moq_net::track::Producer,
	pub claims: &'a moq_net::track::Requests,
	pub current: Option<Writing>,
}

#[derive(Clone)]
pub(crate) struct Video {
	pub info: Resolved,
	/// The source rendition's catalog entry (codec + container).
	pub config: VideoConfig,
	/// The codec implementations, devices, and resize the transcode was configured with.
	pub transcode: crate::Config,
	/// Where to report that this rung is encoding.
	pub active: crate::active::Producer,
	/// The handle this rung's output is counted on, the one a caller bills.
	pub rendition: crate::active::Rendition,
	/// Where a capped rung's frame grid is pinned, shared with every other session and fetch.
	pub anchor: Anchor,
	/// The encoder this rung keeps open between live sessions, when the transcoder warms them.
	pub warm: Option<warm::Slot>,
}

impl<M: Media> Rung<M> {
	/// Wait for a place in the session budget, held until the permit drops; `None` without one.
	async fn session(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
		Some(self.media.sessions()?.serve().await)
	}
}

impl Rung {
	async fn pipeline(&self, session: Option<tokio::sync::OwnedSemaphorePermit>) -> Result<Pipeline, Error> {
		Pipeline::new(self, session).await
	}

	fn container(&self) -> Result<moq_mux::catalog::hang::Wire, Error> {
		Ok(moq_mux::catalog::hang::Wire::try_from(&self.media.config)?)
	}

	/// An encoder producing this rung's rendition, scaling what it is fed to the
	/// rung size.
	///
	/// The scale runs on the sink's own thread rather than the caller's: frames
	/// arrive at the source's native size (one decode feeds every rung), and a
	/// CPU resize per rung per frame on the rung task would pin runtime workers.
	///
	/// `color` is the space the frames reaching it are in, as the decoder
	/// labelled them. A rung below 576 lines fed by an HD source carries the
	/// source's space, not the one its own size implies, so leaving this to the
	/// encoder's size guess would label the rung wrongly.
	///
	/// A [`Sink`](moq_video::encode::Sink) rather than a bare `Encoder`: both
	/// callers hold it across `.await`, so on a multi-thread runtime the future
	/// can migrate workers between opening the codec and dropping it. The Windows
	/// backend's COM apartment is per-thread, so that would leak the opening
	/// worker's initialization and uninitialize COM on one that never initialized
	/// it. The sink owns a thread and stays on it.
	///
	/// Opens holding `session`, handed back with the result; see [`crate::config::opening`].
	async fn encode(
		&self,
		color: moq_video::Color,
		session: Option<tokio::sync::OwnedSemaphorePermit>,
	) -> (
		Result<moq_video::encode::Sink, Error>,
		Option<tokio::sync::OwnedSemaphorePermit>,
	) {
		let config = encoder_config(&self.media.transcode, &self.media.info, color);
		let (sink, session) =
			crate::config::opening(session, async move { moq_video::encode::Sink::open(&config).await }).await;
		(sink.map_err(Error::from), session)
	}
}

/// The encoder configuration serving rung `info`, for frames in `color`.
pub(crate) fn encoder_config(
	transcode: &crate::Config,
	info: &Resolved,
	color: moq_video::Color,
) -> moq_video::encode::Config {
	let mut config = transcode.encoder(info);
	config.color = Some(color);
	// Every source group boundary is a cut; the join is only a backstop
	// against pathologically long source groups.
	config.join = std::time::Duration::from_secs(8);
	config
}

/// `None` is a live group not claimed yet: it is created with its first encoded frame, so
/// until then there is nothing to end.
/// The output group once claimed, and the source group's start it mirrors, which frame 0 is
/// stamped at.
pub(crate) struct Writing(pub Option<moq_net::group::Producer>, pub u64);

impl Writing {
	pub(crate) fn close(self, end: Option<u64>) -> moq_net::Result<()> {
		match end {
			Some(end) => self.finish_at(end),
			None => self.finish(),
		}
	}

	fn finish(mut self) -> moq_net::Result<()> {
		self.0.take().map_or(Ok(()), |group| {
			#[expect(
				deprecated,
				reason = "drops the writer instead in 0.23, as a partial group must not claim an end"
			)]
			group.finish().map(drop)
		})
	}

	fn finish_at(mut self, end: u64) -> moq_net::Result<()> {
		self.0.take().map_or(Ok(()), |group| group.finish_at(end).map(drop))
	}

	pub(crate) fn abort(self) {
		drop(self.0);
	}
}

impl std::ops::Deref for Writing {
	type Target = moq_net::group::Producer;
	fn deref(&self) -> &Self::Target {
		self.0.as_ref().expect("owned group")
	}
}

impl std::ops::DerefMut for Writing {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.0.as_mut().expect("owned group")
	}
}

/// How the live path ended, which decides how the output track ends.
#[derive(Clone, Copy)]
enum Ended {
	/// The source track finished: finish this one too, once nothing else can add a group.
	Finished,
	/// The ladder retired the rung: drop it, and a reader asking again is refused with NotFound.
	Retired,
	/// Anything else (closed under us, or the source gone without finishing): drop it
	/// unfinished.
	Unfinished,
}

/// Serve one requested rung track until it closes or the source ends.
pub(crate) fn serve<M: Media>(
	rung: Rung<M>,
	request: moq_net::track::Request,
) -> impl Future<Output = Result<(), Error>> {
	// Grab the group-request handle before accepting: a Request is dynamic from
	// birth, so a fetch racing the acceptance queues instead of failing.
	let dynamic = request.requests();
	// The live path claims each group through a handle of its own: a fetch may already hold a
	// group above the one it reaches.
	let claims = dynamic.clone();
	// In the source's timescale, so each output group has its source group's key.
	let info = hang::container::track_info(M::PRIORITY).with_timescale(rung.scale);
	let producer = request.accept(info);
	async move {
		// How the live path ended, once it has.
		let (ended, mut finishing) = tokio::sync::watch::channel(None);

		let live = async {
			// Released as the live path ends, so it holds admission open no longer than that.
			let claims = claims;
			let result = live(&rung, &producer, &claims).await;
			let _ = ended.send(Some(*result.as_ref().unwrap_or(&Ended::Unfinished)));
			result
		};
		let (live, fetches) = tokio::join!(live, fetches(&rung, dynamic, &mut finishing));

		// Only a source that finished finishes the track; every other ending drops it
		// unfinished. A rung closed or cut off from its source can have its name served
		// again, and that serve starts over, so a finish here would declare an end below
		// groups a relay still caches for the name. A drop declares no end. A retired
		// rung's name is never minted again, so a reader asking for it again reads NotFound.
		//
		// Finished here rather than in `live`, because the boundary is only known once
		// no fetch can still claim a group. `finish` sets the exclusive boundary one
		// past the highest group produced so far (0 when none was), and a group at or
		// above it is refused. A fetch still opening its decoder has produced nothing
		// to count, so finishing then would reject the very group it was fetching.
		match (live, fetches) {
			(Ok(Ended::Finished), Ok(())) => {
				drop(producer.finish()?);
				Ok(())
			}
			// Returning drops the track unfinished, so subscribers see an end rather than a stall.
			(live, fetches) => live.map(|_| ()).and(fetches),
		}
	}
}

/// Wait until the track has demand, or none, returning at once if
/// that already holds. A fresh clone reports the current value first, so a
/// change seen through [`moq_net::track::Demand::wanted`] instead is never missed.
pub(crate) async fn until_wanted(demand: &moq_net::track::Demand, wanted: bool) -> moq_net::Result<()> {
	let mut demand = demand.clone();
	while demand.wanted_changed().await? != wanted {}
	Ok(())
}

/// Wait for a subscription reaching the live edge to appear or disappear.
/// The edge only advances, so it cannot turn history into live demand. The
/// live loop rechecks demand on each new group for ranges the edge passes.
async fn until_live(track: &moq_net::track::Producer, wanted: bool, edge: Option<u64>) -> moq_net::Result<()> {
	// Read through the change cursor alone so no change after a read is missed.
	// The accepted track's cursor is untouched, so its clone starts at no subscriber.
	let mut cursor = track.clone();
	let mut subscription = None;
	let noop = kio::Waiter::noop();
	while let std::task::Poll::Ready(changed) = cursor.poll_subscription_changed(&noop) {
		subscription = changed?;
	}
	while subscription.as_ref().is_some_and(|sub| reaches_live(sub, edge)) != wanted {
		subscription = cursor.subscription_changed().await?;
	}
	Ok(())
}

/// Whether `subscription` reaches the live edge, the newest source group `edge`: some range is
/// open or ends at or past it. As moq-net judges a copy's feed,
/// ranges wholly below it read only history, which fills serve.
///
/// Before any group, only an open range or a live join does. A paused source's feed may never
/// deliver a group to place the edge by, so a bounded history range counted as live would hold
/// the serving session its own fills then wait behind.
fn reaches_live(subscription: &moq_net::track::Subscription, edge: Option<u64>) -> bool {
	subscription.ranges.iter().any(|range| match (range.end, edge) {
		(None, _) => true,
		// A time end is the last key it reads.
		(Some(last), Some(edge)) => last >= edge,
		// A live join starts at the edge, wherever it turns out to be.
		(Some(_), None) => matches!(range.start, moq_net::track::Start::Live { .. }),
	})
}

/// A session can resume even after expiry, until it finishes the open group.
/// Retirement alone makes that boundary final.
enum Phase {
	Active,
	Lingering(Box<kio::clock::Sleep>),
	Leaving(Box<kio::clock::Sleep>),
	Retiring(Box<kio::clock::Sleep>),
}

impl Phase {
	fn update(&mut self, wanted: bool, linger: Duration) {
		match (&*self, wanted) {
			(Self::Retiring(_), _) => {}
			(_, true) => *self = Self::Active,
			(Self::Active, false) if linger.is_zero() => {
				*self = Self::Leaving(Box::new(kio::clock::sleep(GROUP_STALL)))
			}
			(Self::Active, false) => *self = Self::Lingering(Box::new(kio::clock::sleep(linger))),
			// Neither another frame nor a new group extends linger.
			_ => {}
		}
	}

	async fn expired(&mut self, current: Option<&Writing>, producer: &moq_net::track::Producer, edge: Option<u64>) {
		match self {
			Self::Active => return std::future::pending().await,
			Self::Lingering(timer) => return timer.await,
			Self::Leaving(timer) | Self::Retiring(timer) => timer.await,
		}
		// A retired rung no longer resumes, but its live viewers still get the tail.
		if matches!(self, Self::Retiring(_)) {
			let _ = until_live(producer, false, edge).await;
		}
		// A reader can keep the open group after dropping its subscription.
		if let Some(group) = current.and_then(|writing| writing.0.as_ref()) {
			let mut demand = group.demand();
			while demand.wanted_changed().await.unwrap_or(false) {}
		}
	}

	fn stopping(&self) -> bool {
		matches!(self, Self::Leaving(_) | Self::Retiring(_))
	}

	/// An idle session can wait for demand again. A retired rung cannot.
	fn at_boundary(&self) -> Option<Ended> {
		matches!(self, Self::Retiring(_)).then_some(Ended::Retired)
	}
}

/// The live path: wait for demand, attach to the shared decode [`Feed`], and
/// encode its frames group for group until demand and any idle linger end.
/// All active rungs share the source subscription and decode. Each video
/// rung resizes and encodes on its own encoder thread.
///
/// Reports how it ended rather than ending the track: [`serve`] owns that, once
/// the fetches in flight can no longer add a group.
///
/// Claims and skips go through `claims`, the track's fill handler, since a fetch may have
/// produced a group above the one this path reaches.
async fn live<M: Media>(
	rung: &Rung<M>,
	producer: &moq_net::track::Producer,
	claims: &moq_net::track::Requests,
) -> Result<Ended, Error> {
	let live_wanted = |edge| producer.subscription().is_some_and(|sub| reaches_live(&sub, edge));
	// The newest source group this rung has seen start, which a subscription has to reach.
	let mut edge = None;
	let mut retire = rung.retire.clone();
	let mut ending = rung.ending.clone();

	loop {
		tokio::select! {
			wanted = until_live(producer, true, edge) => if wanted.is_err() {
				// The output track closed; nothing more to serve.
				return Ok(Ended::Unfinished);
			},
			// A broadcast end carries no error; stop the idle rung.
			() = rung.broadcast.closed() => return Ok(Ended::Unfinished),
			() = retire.fired() => return Ok(Ended::Retired),
			() = ending.fired() => return Ok(Ended::Unfinished),
		}

		// The session's encoder holds its place in the budget for as long as it serves,
		// so wait for one before attaching to the feed. Demand that leaves, a retirement or
		// a closing broadcast gives up the wait.
		let session = tokio::select! {
			session = rung.session() => session,
			unused = until_live(producer, false, edge) => {
				if unused.is_err() {
					return Ok(Ended::Unfinished);
				}
				continue;
			}
			() = rung.broadcast.closed() => return Ok(Ended::Unfinished),
			() = retire.fired() => return Ok(Ended::Retired),
			// Before attaching a new feed: a source ending may never end the wait for a session.
			() = ending.fired() => return Ok(Ended::Unfinished),
		};
		// The wait is unbiased, so a session freed as the catalog ends can still win it.
		if ending.is_fired() {
			return Ok(Ended::Unfinished);
		}

		let mut listener = rung.feed.listen();
		let mut live = Live {
			rung,
			producer,
			claims,
			session: rung.media.start(session)?,
			current: None,
		};
		let mut phase = Phase::Active;
		let ended = 'session: loop {
			if phase.stopping() && live.current.is_none() {
				break 'session phase.at_boundary();
			}
			let active = matches!(phase, Phase::Active);
			let lingering = matches!(phase, Phase::Lingering(_));
			let retiring = matches!(phase, Phase::Retiring(_));
			let item = tokio::select! {
				// A queued group must not get ahead of a ready expiry. Give a
				// returning viewer first chance to keep the existing session.
				biased;
				changed = until_live(producer, !active, edge), if !retiring => {
					if changed.is_err() {
						break 'session Some(Ended::Unfinished);
					}
					phase.update(!active, rung.linger);
					continue;
				}
				_ = producer.closed(), if !active => break 'session Some(Ended::Unfinished),
				() = retire.fired(), if !retiring => {
					phase = match phase {
						Phase::Lingering(_) => break 'session Some(Ended::Retired),
						Phase::Leaving(timer) => Phase::Retiring(timer),
						_ => Phase::Retiring(Box::new(kio::clock::sleep(GROUP_STALL))),
					};
					continue;
				}
				// Active viewers still drain a finishing source through Item::Finished.
				() = ending.fired(), if lingering => break 'session Some(Ended::Unfinished),
				() = rung.broadcast.closed(), if lingering => break 'session Some(Ended::Unfinished),
				() = phase.expired(live.current.as_ref(), producer, edge) => {
					let Phase::Lingering(mut timer) = phase else {
						break 'session phase.at_boundary();
					};
					timer.reset(timer.deadline().saturating_add(GROUP_STALL));
					phase = Phase::Leaving(timer);
					continue;
				}
				item = listener.recv() => item,
			};

			let Some(item) = item else {
				// A failed feed abandons only the group in progress. Audio may
				// still hold a completed group waiting for its successor.
				M::item(&mut live, Item::Lost).await?;
				return Ok(Ended::Unfinished);
			};
			// Advancing the edge can leave a bounded subscription behind even
			// though no subscription changed.
			if let Item::Group(sequence) = &item {
				edge = edge.max(Some(*sequence));
				phase.update(live_wanted(edge), rung.linger);
				if phase.stopping() {
					break 'session phase.at_boundary();
				}
			}
			if let Item::Skip(groups) = &item {
				claims.skip_groups(groups.clone());
			}
			let frame = matches!(item, Item::Frame { .. });
			let opening = matches!(item, Item::Group(_));
			let finished = matches!(item, Item::Finished);
			M::item(&mut live, item).await?;
			if frame && let Phase::Leaving(timer) | Phase::Retiring(timer) = &mut phase {
				timer.reset(kio::clock::now().saturating_add(GROUP_STALL));
			}
			if finished {
				return Ok(Ended::Finished);
			}
			// A video cut may have awaited its encoder while the last viewer
			// left. Before the first frame there is still nothing to finish.
			if opening || live.current.is_none() {
				phase.update(live_wanted(edge), rung.linger);
				if phase.stopping() {
					break 'session phase.at_boundary();
				}
			}
		};
		if let Some(output) = live.current.take() {
			output.abort();
		}
		M::item(&mut live, Item::Finished).await?;
		if let Some(ended) = ended {
			return Ok(ended);
		}
		// Releases the shared decode session, when this was the last rung.
		drop(listener);
		M::park(live.session).await;
	}
}

/// The fetch path: serve fills of specific (past) groups, each one group at a time.
///
/// Fill tasks run under a local [`JoinSet`](tokio::task::JoinSet) rather than
/// detached. Retirement, the source track finishing, or the live path ending after the source
/// catalog did, takes whatever the handler already had queued, refuses later fills until the
/// live path, which claims through a clone, has ended too, then closes admission by dropping the handler,
/// and drains those fetches before the track ends. Until then each fill keeps pace with its readers,
/// even once the catalog has ended, since the live path may still be serving. Other
/// teardown aborts them, so no source subscription or encoder session survives a failed
/// track. A semaphore bounds how many groups transcode at once; a fill waiting on its
/// readers between groups holds none.
///
/// Owns the handler rather than borrowing it, since closing admission is
/// dropping it.
async fn fetches<M: Media>(
	rung: &Rung<M>,
	dynamic: moq_net::track::Requests,
	finishing: &mut tokio::sync::watch::Receiver<Option<Ended>>,
) -> Result<(), Error> {
	let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES));
	// Fires as admission closes, so the fills serve what they owe without waiting on readers.
	let (drainer, draining) = Retire::channel();
	let mut tasks = tokio::task::JoinSet::new();
	let mut retire = rung.retire.clone();
	let mut retired = false;

	loop {
		// Reap finished fetches so the set doesn't grow without bound.
		while tasks.try_join_next().is_some() {}

		let fill = tokio::select! {
			biased;
			() = retire.fired() => {
				retired = true;
				break;
			},
			_ = finishing.wait_for(Option::is_some) => break,
			fill = dynamic.requested_fill() => match fill {
				Ok(Some(fill)) => fill,
				// The output track ended; nothing more to serve.
				Ok(None) | Err(_) => break,
			},
		};

		spawn_fill(&mut tasks, rung.clone(), fill, limit.clone(), draining.clone());
	}

	// A rung ending with its source catalog has its live path done, so it drains what it owes.
	// So does one whose source track finished: a publisher may finish its media before its
	// catalog, and the track then finishes cleanly, so a fill it accepted must still land.
	let finished = matches!(*finishing.borrow(), Some(Ended::Finished));
	if retired || finished || rung.ending.is_fired() {
		drainer.send_replace(true);
		// A consumer that asked for a group before retirement is already waiting on
		// it, whether or not this loop had reached it yet: the fill queues on the
		// dynamic handler the moment the fetch is made. Take what is queued now, so
		// dropping the handler below does not cancel a fetch that beat retirement.
		//
		// Taken in one pass, before waiting on anything; later fills are refused until the
		// live path ends, and then the handler drops. A consumer holding the retired
		// track can keep fetching, and the handler admits a cache miss for as long as any
		// clone is alive, so a drain that served them too would never finish. The fills
		// already popped are served here, so they are unaffected.
		loop {
			tokio::select! {
				biased;
				fill = dynamic.requested_fill() => match fill {
					Ok(Some(fill)) => spawn_fill(&mut tasks, rung.clone(), fill, limit.clone(), draining.clone()),
					// The output track ended; nothing left to serve.
					Ok(None) | Err(_) => break,
				},
				// Nothing queued: everything that beat retirement is spoken for.
				() = std::future::ready(()) => break,
			}
		}
		// The live path's `claims` clone keeps admission open until it ends, so refuse what
		// arrives meanwhile, beside the drain rather than after it: a fill nobody takes would
		// leave its fetch waiting on the open live group. The refusal is a retryable Cancel even
		// on a retired rung: the live path or the drain may yet publish the group, and refusing
		// only what neither will needs per-key coverage this loop doesn't track. The handler
		// drops once the live path ends, before `serve` ends the track, and its release skips
		// the keys below the newest group that no fill produced, as any last handle's does.
		let mut finishing = finishing.clone();
		let refuse = async move {
			loop {
				tokio::select! {
					biased;
					_ = finishing.wait_for(Option::is_some) => break,
					// Refused for now, recording nothing: the fetch ends at once.
					fill = dynamic.requested_fill() => match fill {
						Ok(Some(fill)) => fill.refuse_groups(
							fill.floor()..fill.end(),
							moq_net::Error::Stream(moq_net::StreamError::Cancel),
						),
						Ok(None) | Err(_) => break,
					},
				}
			}
		};

		// Finish every group the handler accepted, or its producer stays open and
		// the fetch stalls forever. `serve` ends the track only once this returns,
		// which is what leaves every one of these groups writable.
		let drain = async {
			while let Some(result) = tasks.join_next().await {
				if let Err(err) = result {
					tracing::warn!(%err, "transcode fetch task panicked");
				}
			}
		};
		tokio::join!(refuse, drain);
	} else {
		// A closed or failed track has no result left to preserve.
		tasks.shutdown().await;
	}

	Ok(())
}

/// Spawn one fill, taking a slot of `limit` for each group it transcodes, once the source
/// group is in hand: waiting on the source holds no encoder session. It stops waiting on its
/// readers once `draining` fires.
fn spawn_fill<M: Media>(
	tasks: &mut tokio::task::JoinSet<()>,
	rung: Rung<M>,
	mut fill: moq_net::track::FillGroups,
	limit: Arc<Semaphore>,
	mut draining: Retire,
) {
	tasks.spawn(async move {
		let mut last = None;
		loop {
			// A group at a time as its readers pick them up, so a wide fetch never evicts its
			// own earlier groups before they are read. The slot is released before waiting on
			// them, so a reader that stops reading never holds an encoder session.
			//
			// Once draining, the track ends only after this drain, so serve what is still owed
			// without waiting on a reader that may never read again. Each group once: one this
			// fill left unanswered is not asked for again.
			let sequence = tokio::select! {
				biased;
				() = draining.fired() => fill.wanted().filter(|sequence| last != Some(*sequence)),
				sequence = fill.wanted_changed() => sequence,
			};
			let Some(sequence) = sequence else { break };
			last = Some(sequence);
			// fetch reports failures before releasing its readers.
			let _ = fetch(&rung, &fill, sequence, &limit).await;
		}
	});
}

/// Transcode group `sequence` of a fill, fetching it from the source, or for a reader's time
/// start the source group containing that time.
///
/// The group is dropped only once the source says it no longer has it. Any other
/// failure while someone still wants the group refuses it for those readers alone,
/// so a later reader asks again. Once nobody wants the group, it is left unanswered
/// instead, releasing the slot for the groups the fill still owes: its last reader
/// already left it, and accepting afterwards would cache the group a fresh fill is
/// about to serve.
pub(crate) async fn fetch<M: Media>(
	rung: &Rung<M>,
	fill: &moq_net::track::FillGroups,
	sequence: u64,
	limit: &Semaphore,
) -> Result<(), Error> {
	let groups = sequence..sequence + 1;
	let refuse = |err: moq_net::Error| fill.refuse_groups(groups.clone(), err);
	// A fresh encode of this group need not match the bytes the reader's head
	// came from (the live encoder, or an earlier fetch), so its tail cannot
	// continue that head. Refuse it so the reader moves on to the next group
	// boundary instead of decoding a splice; a reader of the whole group still
	// gets it.
	let frame = fill.frame_start(sequence);
	if frame != 0 {
		tracing::debug!(sequence, frame, "refusing a fetch that starts mid-group");
		refuse(moq_net::Error::Stream(moq_net::StreamError::NotSupported));
		return Ok(());
	}

	let time = fill.is_time_start() && sequence == fill.start().group && fill.floor() < sequence;
	if !time && let Some(sealed) = rung.media.sealed_span(sequence) {
		let overlap = sealed.start.max(fill.start().group)..sealed.end.min(fill.end());
		fill.refuse_groups(overlap, moq_net::Error::Stream(moq_net::StreamError::NotFound));
		return Ok(());
	}
	let track = match rung.broadcast.track(&rung.source) {
		Ok(track) => track,
		Err(err) => {
			tracing::warn!(%err, sequence, "transcode fetch failed");
			refuse(err.clone());
			return Err(err.into());
		}
	};
	// A reader's time start asks for the group containing the time, which may start below it, as
	// far down as the fill's floor. The key alone names no group there, so the source places it.
	// A key past the source's newest group waits for the source to produce it.
	let newest = track.clone().poll_largest(&kio::Waiter::noop());
	let ahead = matches!(newest, std::task::Poll::Ready(Some(largest)) if sequence > largest.group);
	let mut retire = rung.retire.clone();
	let located = tokio::select! {
		biased;
		_ = fill.unwanted(sequence) => return abandon(sequence),
		located = locate(&track, fill, sequence, time) => located,
		// Placing a time waits on the source's next group while it holds none, and a key past its
		// newest group on the source producing it, which a retired rung's drain can't. Nothing
		// says the source lacks it, so it is refused, not dropped: a key past the edge as never
		// produced here, and a time retryably, since the source may already hold its group.
		() = retire.fired(), if time || ahead => {
			let refusal = match ahead {
				true => moq_net::StreamError::NotFound,
				false => moq_net::StreamError::Cancel,
			};
			refuse(moq_net::Error::Stream(refusal));
			return Ok(());
		}
	};
	// The output group has its source group's key. The read placing a time stays held until
	// the group is transcoded, as the interest its group arrived on.
	let (_, mut source, _placing) = match located {
		Ok(Some(found)) => found,
		// No group starts from the floor through the time.
		Ok(None) if time => {
			fill.drop_groups(sequence..sequence + 1);
			return Ok(());
		}
		Ok(None) => {
			return drop_gap(rung, &track, fill, sequence)
				.await
				.inspect_err(|err| tracing::warn!(%err, sequence, "transcode gap lookup failed"));
		}
		Err(err) => {
			tracing::warn!(%err, sequence, "transcode fetch failed");
			refuse(err.clone());
			return Err(err.into());
		}
	};

	let _permit = tokio::select! {
		biased;
		_ = fill.unwanted(sequence) => return abandon(sequence),
		permit = limit.acquire() => permit.expect("the semaphore stays open"),
	};

	// Own the writer here: a codec error after acceptance must be logged before
	// dropping the writer wakes the reader, just as before an explicit refusal.
	let mut output = Writing(None, source.start);
	if let Err(err) = M::fetch(rung, fill, &mut source, sequence, &mut output).await {
		tracing::warn!(%err, sequence, "transcode fetch failed");
		if output.0.is_none() {
			refuse(moq_net::Error::Stream(moq_net::StreamError::Internal));
		}
		return Err(err);
	}
	output
		.close(source.end())
		.inspect_err(|err| tracing::warn!(%err, sequence, "transcode fetch failed"))?;
	Ok(())
}

/// The source group fill key `sequence` names, its start, and for a `time` start the read that
/// placed it, or `None` when the source has none: no group at the key, or for a time, none
/// containing it from the fill's floor.
async fn locate(
	track: &moq_net::track::Consumer,
	fill: &moq_net::track::FillGroups,
	sequence: u64,
	time: bool,
) -> moq_net::Result<Option<(u64, moq_net::group::Consumer, Option<moq_net::track::Ordered>)>> {
	if !time {
		let options = moq_net::group::Fetch::default().with_priority(fill.priority());
		return match track.fetch_group(sequence, options).await {
			Ok(group) => Ok(Some((sequence, group, None))),
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound | moq_net::StreamError::Skip))
			| Err(moq_net::Error::Skipped) => Ok(None),
			Err(err) => Err(err),
		};
	}
	// FillGroups places a pause by accepting the preceding group and finishing it at
	// its End. A bounded lookup of End - 1 supplies that group without a new fill API.
	let found = newest(track, fill.floor(), sequence, fill.priority()).await?;
	Ok(found.map(|(group, placing)| (group.start, group, Some(placing))))
}

/// The newest source group starting from `from` through `time`, with the read holding it: the
/// group containing `time` when one does.
///
/// In a pause the floor names the preceding group's exclusive End.
async fn newest(
	track: &moq_net::track::Consumer,
	from: u64,
	time: u64,
	priority: i8,
) -> moq_net::Result<Option<(moq_net::group::Consumer, moq_net::track::Ordered)>> {
	use moq_net::track::{Order, Range, Start, Subscription};

	let (group, read) = containing(track, time, priority).await?;
	if let Some(group) = group {
		return Ok((from..=time).contains(&group.start).then_some((group, read)));
	}
	if let Some(end) = read.floor() {
		if end <= from {
			return Ok(None);
		}
		// A key-only source or an unplaced time can also name the time itself. Never
		// recurse: the second read may land in the same pause, or the group may be gone.
		if end <= time {
			let (group, placing) = containing(track, end - 1, priority).await?;
			if let Some(group) = group {
				return Ok((from..end).contains(&group.start).then_some((group, placing)));
			}
		}
	}
	drop(read);

	// No usable placement (older wire or a lost predecessor). In particular a descending
	// fill must not drop the whole span on a miss at one key. Verify the newest available
	// candidate in key order, since arrival order alone cannot establish it.
	let span = |from: u64, order: Order| {
		Subscription::default().with_ranges([Range::from(Start::Time(from))
			.with_end(time)
			.with_priority(priority)
			.with_order(order)])
	};
	let mut candidates = track.subscribe(span(from, Order::Descending)).await?;
	let candidate = loop {
		match candidates.recv_group().await? {
			Some(group) if (from..=time).contains(&group.start) => break group.start,
			Some(_) => {}
			None => return Ok(None),
		}
	};
	drop(candidates);

	let mut read = track.subscribe(span(candidate, Order::Ascending)).await?.ordered();
	let mut newest = None;
	// A group given up on is no source group.
	while let Some(group) = read.next_group().await? {
		if group.start > time {
			break;
		}
		if group.start >= from {
			newest = Some(group);
		}
	}
	Ok(newest.map(|group| (group, read)))
}

/// The source group containing `time`, placed as any reader of the source places it: the newest
/// starting at or before it, unless that group ended whole before it. Returned with the read
/// holding it, whose floor also places a pause when no group contains the time.
async fn containing(
	track: &moq_net::track::Consumer,
	time: u64,
	priority: i8,
) -> moq_net::Result<(Option<moq_net::group::Consumer>, moq_net::track::Ordered)> {
	use moq_net::track::{Order, Range, Start, Subscription};

	let subscription = Subscription::default().with_ranges([Range::from(Start::Time(time))
		.with_end(time)
		.with_priority(priority)
		.with_order(Order::Ascending)]);
	let mut read = track.subscribe(subscription).await?.ordered();
	Ok((read.next_group().await?, read))
}

/// Drop the run of output groups around `sequence`, which the source doesn't have, up to the
/// source groups on either side of it.
///
/// Keys are media times, so most of them name no group between two of the source's. Fetching
/// each would cost one request per tick of the gap; one bounded read of the source, in key order,
/// finds the groups around the miss instead, and the span between them is dropped at once.
/// Ascending, the read starts at the group containing the miss, already answered, and goes on to
/// the next one. Descending, it looks up only the newest source group below the miss, which
/// a pause places by the preceding End. Only a missing placement or predecessor needs
/// the older span read.
///
/// The miss itself is dropped first. A source holding no group at all resolves no time until it
/// holds one, as it would for any reader of it, so the lookup for the rest then waits for the
/// source's next group, the next group's readers leaving, or the rung retiring. A retired rung's
/// drain can't wait on the source's media, so one whose lookup can't answer at once refuses the
/// rest of the fill, the way it is being filled, in one call: nothing says the source lost it.
async fn drop_gap<M: Media>(
	rung: &Rung<M>,
	track: &moq_net::track::Consumer,
	fill: &moq_net::track::FillGroups,
	sequence: u64,
) -> Result<(), Error> {
	use moq_net::track::{Order, Range, Start, Subscription};

	// The miss is the source's answer, so its readers have it at once, whatever the lookup for
	// the rest of the gap waits on.
	fill.drop_groups(sequence..sequence + 1);

	let first = fill.start().group;
	let end = fill.end();
	let below = matches!(fill.order(), Order::Descending);
	// The rest of the gap, the way the fill is being filled, starting from the group next to
	// the miss. A fill with none past it has nothing more to find.
	let (rest, next) = match below {
		true => (first..sequence, sequence.checked_sub(1).filter(|next| *next >= first)),
		false => (sequence + 1..end, Some(sequence + 1).filter(|next| *next < end)),
	};
	let Some(next) = next else {
		return Ok(());
	};
	// The source groups next to the miss: the newest starting below it, and the first at or past it.
	let around = async {
		if below {
			// The fill holds a key below the miss, so there is one to look up through.
			let before = newest(track, first, sequence - 1, fill.priority()).await?;
			return Ok::<_, moq_net::Error>((before.map(|(group, _)| group.start), None));
		}
		// Read in key order from the group containing the miss through the fill's last key, which
		// it has since it holds the miss.
		let subscription = Subscription::default().with_ranges([Range::from(Start::Time(sequence))
			.with_end(end - 1)
			.with_priority(fill.priority())
			.with_order(Order::Ascending)]);
		let mut groups = track.subscribe(subscription).await?.ordered();
		let mut before = None;
		// A group given up on is no source group.
		while let Some(group) = groups.next_group().await? {
			if group.start >= sequence {
				return Ok((before, Some(group.start)));
			}
			before = Some(group.start);
		}
		Ok((before, None))
	};
	let mut retire = rung.retire.clone();
	let (before, after) = tokio::select! {
		biased;
		// Nobody waits on the group next to the miss any more: the fill moves on to what it
		// still owes, and a miss there looks again.
		_ = fill.unwanted(next) => return abandon(next),
		around = around => match around {
			Ok(around) => around,
			// The miss is settled; the rest is left to the fill, which asks for it next.
			Err(err) => return Err(err.into()),
		},
		() = retire.fired() => {
			// Nothing says the source lost the rest, so it is refused rather than named lost: a
			// later reader asks the rung that replaces this one. The retired rung never produces
			// it, so it is refused as not found, as `fetch` does past the source's edge.
			fill.refuse_groups(rest, moq_net::Error::Stream(moq_net::StreamError::NotFound));
			return Ok(());
		}
	};

	let span = match below {
		true => before.map_or(first, |before| before.saturating_add(1)).max(first)..sequence,
		false => rest.start..after.map_or(end, |after| after.min(end)),
	};
	fill.drop_groups(span);
	Ok(())
}

/// Leave a group nobody is waiting on: its fill no longer owes it, so this encode must not
/// publish the group a fresh fill is about to serve.
fn abandon(sequence: u64) -> Result<(), Error> {
	tracing::debug!(sequence, "leaving a fetch nobody wants");
	Ok(())
}

impl Media for Video {
	type Source = VideoConfig;
	type Session = (Encoder, crate::active::Guard, Decimate);
	const PRIORITY: i8 = hang::catalog::PRIORITY.video;

	fn sessions(&self) -> Option<&crate::Sessions> {
		self.transcode.lifecycle.sessions()
	}

	fn start(&self, permit: Option<tokio::sync::OwnedSemaphorePermit>) -> Result<Self::Session, Error> {
		Ok((
			Encoder {
				warm: self.warm.clone(),
				..Encoder::new(permit)
			},
			self.active.attach(&self.rendition),
			Decimate::new(self.info.cadence, self.anchor.clone()),
		))
	}

	async fn park((encoder, active, _): Self::Session) {
		// Idle from here on, whatever becomes of its encoder.
		drop(active);
		encoder.park().await;
	}

	async fn item(live: &mut Live<'_, Self>, item: Item<Arc<moq_video::Frame>>) -> Result<(), Error> {
		let (encoder, active, decimate) = &mut live.session;
		match item {
			Item::Group(start) => {
				// Don't let a buffered picture from an abandoned group precede the new IDR.
				encoder.flush().await?;
				while encoder.receive()?.is_some() {}
				if let Some(output) = live.current.take() {
					output.abort();
				}
				encoder.cut().await?;
				decimate.restart();
				// A fetch already serving this group wins. A fetch racing the first picture
				// competes atomically with claim_drain below.
				if !live.claims.has_group(start) {
					live.current = Some(Writing(None, start));
				}
			}
			Item::Frame { frame, ready } if live.current.is_some() => {
				if decimate.keep(frame.timestamp)? {
					encoder.encode_live(live.rung, frame, ready).await?;
				}
				claim_drain(&mut live.current, live.producer, live.claims, active, encoder)?;
			}
			Item::End(end) if live.current.is_some() => {
				encoder.flush().await?;
				claim_drain(&mut live.current, live.producer, live.claims, active, encoder)?;
				if let Some(output) = live.current.take() {
					output.close(end)?;
				}
			}
			Item::Lost | Item::Finished => {
				if let Some(output) = live.current.take() {
					output.abort();
				}
			}
			Item::Skip(_) | Item::Frame { .. } | Item::End(_) => {}
		}
		Ok(())
	}

	async fn fetch(
		rung: &Rung,
		fill: &moq_net::track::FillGroups,
		source: &mut moq_net::group::Consumer,
		sequence: u64,
		output: &mut Writing,
	) -> Result<(), Error> {
		// A fresh pipeline per fetched group: groups are independently decodable,
		// so the encoder starts clean at the group's keyframe. The open is not
		// raced against demand: a threaded codec keeps opening its session after
		// the future drops, so cancelling it would free this fetch's slot while
		// that session still exists. The check before accept covers a caller who
		// leaves meanwhile.
		// Its encoder takes a session of its own. A reader who leaves while it waits for one
		// gets the group left unanswered, encoding nothing.
		let session = tokio::select! {
			biased;
			_ = fill.unwanted(sequence) => return abandon(sequence),
			session = rung.session() => session,
		};
		let mut pipeline = rung.pipeline(session).await?;
		let container = rung.container()?;
		let key = source.start;
		// Accepting is what publishes the group. One last look, so a caller who
		// left while the pipeline was opening does not race a fresh fill.
		if !fill.is_wanted(sequence) {
			return abandon(sequence);
		}

		// Already written, as by the live path: nothing left to serve.
		let Some(group) = fill.accept(key, None)? else {
			return Ok(());
		};
		// A fetch builds its own pipeline, so it is billable work even when the
		// live path is idle. Reference counted, so overlapping the live session
		// bills the rendition once rather than twice.
		let active = rung.media.active.attach(&rung.media.rendition);
		let demand = group.demand();
		output.0 = Some(group);
		let mut first = true;
		loop {
			let wire = match fetch_frame(source, &demand).await? {
				Fetched::Frame(wire) => wire,
				Fetched::End => break,
				Fetched::Stalled => {
					output.0 = None;
					return Ok(());
				}
			};
			for frame in container.decode(wire)? {
				// An endpoint or discontinuity marker, never a picture: see `feed`'s video decode.
				if frame.payload.is_empty() {
					continue;
				}
				let timestamp = frame.timestamp;

				// A group opens on a keyframe by construction, so the first frame is
				// an IDR. The low-level `Container::decode` the transcoder uses does not
				// reconstruct the keyframe bit for legacy sources (that lives in the
				// higher-level container consumer), so `first` is the reliable signal;
				// OR in the container's own flag so CMAF mid-group keyframes still
				// force an output IDR. This flag drives both the decoder (keyframe
				// gating + parameter-set injection) and the encoder (forced IDR).
				let keyframe = frame.keyframe || first;
				first = false;

				pipeline.process(frame.payload, timestamp, keyframe).await?;
				if pipeline.dropped(key) {
					output.0 = None;
					return Ok(());
				}
				drain(output, &active, &mut pipeline.encoder)?;
			}
		}

		// One-shot group: drain both codec stages. Each packet keeps the timestamp of
		// the frame it was encoded from, so the tail stays in step.
		pipeline.flush().await?;
		if pipeline.dropped(key) {
			output.0 = None;
			return Ok(());
		}
		drain(output, &active, &mut pipeline.encoder)?;
		Ok(())
	}
}

pub(crate) enum Fetched {
	Frame(Frame),
	End,
	Stalled,
}

/// After acceptance the fill stops tracking readers. Give each source read a
/// fresh stall window, restarting it whenever the output loses its last reader.
pub(crate) async fn fetch_frame(
	source: &mut moq_net::group::Consumer,
	demand: &moq_net::group::Demand,
) -> moq_net::Result<Fetched> {
	let stalled = async {
		let mut demand = demand.clone();
		loop {
			while demand.wanted_changed().await? {}
			tokio::select! {
				biased;
				changed = demand.wanted_changed() => { changed?; }
				() = kio::clock::sleep(GROUP_STALL) => return Ok(Fetched::Stalled),
			}
		}
	};
	tokio::select! {
		biased;
		frame = source.read_frame() => Ok(frame?.map_or(Fetched::End, Fetched::Frame)),
		result = stalled => result,
	}
}

/// Write everything the encoder has ready to the output group.
fn drain(
	output: &mut moq_net::group::Producer,
	active: &crate::active::Guard,
	encoder: &mut Encoder,
) -> Result<(), Error> {
	while let Some(encoded) = encoder.receive()? {
		write(output, active, encoded)?;
	}
	Ok(())
}

/// [`drain`] into the live group, claiming it with the first frame. Another writer that claimed
/// the start first, a fetch, wins: this rung's copy is dropped, and `current` with it.
fn claim_drain(
	current: &mut Option<Writing>,
	producer: &moq_net::track::Producer,
	claims: &moq_net::track::Requests,
	active: &crate::active::Guard,
	encoder: &mut Encoder,
) -> Result<(), Error> {
	while let Some(encoded) = encoder.receive()? {
		let Some(output) = current else { continue };
		if output.0.is_some() {
			write(output, active, encoded)?;
			continue;
		}
		let size = encoded.frame.payload.len() as u64;
		let start = key_time(output.1, producer.info().timescale)?;
		match claims.claim_group(Frame::new(start, encode(encoded.frame)?))? {
			Some(group) => {
				output.0 = Some(group);
				active.produced(1, size, encoded.ready.map(|ready| ready.elapsed()));
			}
			None => *current = None,
		}
	}
	Ok(())
}

/// Append one encoded frame to the output group in the legacy hang framing,
/// metering it once it reached the track.
///
/// Metered per frame, so the frames written before a failure are banked anyway:
/// they are on the group and a consumer may already have read them, so dropping
/// them from the meters would understate the bill exactly when something went wrong.
fn write(output: &mut moq_net::group::Producer, active: &crate::active::Guard, encoded: Encoded) -> Result<(), Error> {
	let Encoded { frame, ready } = encoded;
	let size = frame.payload.len() as u64;
	match output.latest() {
		// Frame 0 rides at the group's key, which names the group; its prefix keeps the
		// picture's presentation time, which a composition offset can put past the key.
		None => {
			let start = key_time(output.start, output.timescale())?;
			output.write_frame(Frame::new(start, encode(frame)?))?;
		}
		Some(_) => hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		}
		.write_to(output)?,
	}
	active.produced(1, size, ready.map(|ready| ready.elapsed()));
	Ok(())
}

/// Group `start` as a timestamp in the output track's timescale, the source's.
fn key_time(start: u64, timescale: Option<moq_net::Timescale>) -> Result<moq_net::Timestamp, Error> {
	let timescale = timescale.expect("a rung's output track is timed");
	Ok(moq_net::Timestamp::new(start, timescale)?)
}

/// `encoded` in the hang framing, its presentation time in the prefix.
fn encode(encoded: moq_video::encode::Encoded) -> Result<bytes::Bytes, Error> {
	let mut buf = bytes::BytesMut::with_capacity(8 + encoded.payload.len());
	hang::container::Frame {
		timestamp: encoded.timestamp,
		payload: encoded.payload,
	}
	.encode(&mut buf)?;
	Ok(buf.freeze())
}

/// Decode -> resize -> encode for one fetched group of one rung.
///
/// The decoder keeps native source dimensions so the decoded-source meter is
/// exact. The encoder resizes each frame on its own thread, keeping GPU-backed
/// frames on the device for the NVDEC -> NVENC path.
struct Pipeline {
	decoder: moq_video::decode::Sink,
	encoder: Encoder,
	rung: Rung,
	leading: crate::feed::Leading,
	/// Counts the one group this pipeline transcodes, as the live path counts each of its groups.
	decimate: Decimate,
	decoded: crate::active::Decoded,
}

impl Pipeline {
	async fn new(rung: &Rung, session: Option<tokio::sync::OwnedSemaphorePermit>) -> Result<Self, Error> {
		let mut decode = rung.media.transcode.decoder();
		// Keep native source dimensions so the decoded-source meter remains exact.
		decode.scale_hint = None;
		// A `Sink` for the same reason as the encoder above: a fetch task holds this
		// pipeline across a group read, so the codec must own its thread.
		let decoder = moq_video::decode::Sink::open(&rung.media.config, &decode).await?;

		Ok(Self {
			decoder,
			encoder: Encoder::new(session),
			rung: rung.clone(),
			leading: crate::feed::Leading::new(&rung.media.config),
			decimate: Decimate::new(rung.media.info.cadence, rung.media.anchor.clone()),
			decoded: rung.media.active.decoded(),
		})
	}

	/// Transcode one container payload, readying zero or more encoded frames on
	/// the encoder, each carrying the presentation time of the picture it came from.
	async fn process(&mut self, payload: Bytes, timestamp: moq_net::Timestamp, keyframe: bool) -> Result<(), Error> {
		// This group opens on an IDR. The encoder holds the request until a picture
		// actually arrives, which matters because a decoder that buffers returns
		// nothing for the access unit that asked for one.
		if keyframe {
			self.encoder.cut().await?;
		}

		self.leading.submit(timestamp);
		self.decoder.decode(payload, timestamp, keyframe).await?;
		self.transfer().await
	}

	/// Flush the decoder and then the encoder, keeping every frame's timestamp:
	/// a one-shot group's pipeline is done once both codec stages are drained.
	async fn flush(&mut self) -> Result<(), Error> {
		self.decoder.flush().await?;
		self.transfer().await?;
		self.encoder.flush().await
	}

	/// Whether the decoder dropped a picture of source group `key` without failing, so the output
	/// can never be whole.
	fn dropped(&self, key: u64) -> bool {
		let dropped = self.decoder.lost();
		if dropped > 0 {
			tracing::warn!(dropped, group = key, "the decoder dropped pictures of a fetched group");
		}
		dropped > 0
	}

	/// Fetches produce billable frames, but have no live deadline.
	async fn transfer(&mut self) -> Result<(), Error> {
		while let Some(raw) = self.decoder.receive()? {
			self.decoded.record(raw.size());
			if !self.leading.contains(raw.timestamp) && self.decimate.keep(raw.timestamp)? {
				self.encoder.encode(&self.rung, raw, None).await?;
			}
		}
		Ok(())
	}
}

/// The source picture a capped rung places every group on its frame grid from, and its frame on
/// that grid, pinned once by the first picture the rung decodes, live or fetched.
///
/// Each rung incarnation has its own, shared by its every live session, fetch, and later request,
/// so they all keep the same pictures. A new source stream or rate mints a new incarnation. A timestamp truncated to the millisecond sits up to a
/// millisecond off its frame, which could place a group whose frames fall halfway between grid
/// lines either way. Measured from one pinned picture instead, every group lands on the frame it
/// is, so the rate holds across groups.
#[derive(Clone, Debug, Default)]
pub(crate) struct Anchor(Arc<std::sync::OnceLock<Pin>>);

#[derive(Clone, Copy, Debug)]
struct Pin {
	/// The pinned picture's timestamp, in nanoseconds.
	at: i128,
	/// Its frame on a grid anchored at zero, to the nearest.
	frame: i128,
}

/// Which of a group's decoded pictures a rung encodes, by [`Cadence`]: each group's first,
/// which opens the output group on an IDR, then every `divisor`-th picture counted from a grid
/// line of the source frame grid.
///
/// The group's first picture is placed on the grid by its distance from the [`Anchor`]'s, so the
/// rate holds across groups of any length that span the divisor. Off a grid line, it stands in
/// for the next line's picture. A source whose timestamps jitter, or whose timeline jumps, by
/// half a frame or more from the pinned picture's can still misplace a group, until its stream
/// or rate changes.
#[derive(Clone, Debug)]
pub(crate) struct Decimate {
	cadence: crate::catalog::Cadence,
	anchor: Anchor,
	placement: Placement,
}

/// Where a [`Decimate`] is in its group.
#[derive(Clone, Copy, Debug)]
enum Placement {
	/// Before the group's first picture.
	Start,
	/// Placed: how many pictures on the next kept one is.
	Counting { until: u64 },
}

impl Decimate {
	pub(crate) fn new(cadence: crate::catalog::Cadence, anchor: Anchor) -> Self {
		Self {
			cadence,
			anchor,
			placement: Placement::Start,
		}
	}

	/// Count the next picture as its group's first.
	pub(crate) fn restart(&mut self) {
		self.placement = Placement::Start;
	}

	/// Whether to encode the group's next picture, presented at `timestamp`.
	pub(crate) fn keep(&mut self, timestamp: moq_net::Timestamp) -> Result<bool, Error> {
		let crate::catalog::Cadence::Divided { source, divisor } = self.cadence else {
			return Ok(true);
		};
		let divisor = u64::from(divisor.get());
		match &mut self.placement {
			Placement::Counting { until } => {
				*until -= 1;
				if *until > 0 {
					return Ok(false);
				}
				*until = divisor;
				Ok(true)
			}
			Placement::Start => {
				// Frames in nanoseconds are `numerator / (denominator * 1e9)` per nanosecond.
				let per = i128::from(source.denominator()) * 1_000_000_000;
				let nearest = |nanos: i128| (2 * nanos * i128::from(source.numerator()) + per).div_euclid(2 * per);
				let at = i128::try_from(timestamp.as_nanos()?).map_err(|_| moq_net::TimeOverflow)?;
				let pin = *self.anchor.0.get_or_init(|| Pin { at, frame: nearest(at) });
				let frame = pin.frame + nearest(at - pin.at);
				// Off a grid line, the first picture stands in for the next line's.
				let past = frame.rem_euclid(i128::from(divisor)) as u64;
				let next = if past == 0 { divisor } else { 2 * divisor - past };
				self.placement = Placement::Counting { until: next };
				// The group's first picture is kept wherever it falls.
				Ok(true)
			}
		}
	}
}

struct Encoded {
	frame: moq_video::encode::Encoded,
	ready: Option<Instant>,
}

/// Per-listener startup work that must not be charged to live input.
#[derive(Default)]
enum Startup {
	#[default]
	Opening,
	/// Ignore pictures already queued when the encoder finished the cached prefix.
	Draining(Instant),
	/// Queue delay inherited from those ignored pictures, shrinking as the rung catches up.
	Live { inherited: std::time::Duration },
}

/// A rung's encoder, opened from the first frame it is handed: it writes that
/// frame's color space into the bitstream, so it cannot open before one exists.
///
/// Reopened whenever a frame arrives in another space. A source can switch at
/// a keyframe (an SDR insert in an HDR stream), and the encoder refuses a frame
/// it would mislabel, so the rung would otherwise fail on the switch.
#[derive(Default)]
pub(crate) struct Encoder {
	/// The open encoder and the space it signals.
	open: Option<(moq_video::encode::Sink, moq_video::Color)>,
	/// The tail of encoders closed by a switch, received ahead of the open one's output.
	tail: VecDeque<Encoded>,
	startup: Startup,
	/// Pending input times, matched by presentation timestamp because an encoder can buffer,
	/// reorder, or skip pictures. Kept only as far back as the live feed can buffer a rung.
	timing: VecDeque<(moq_net::Timestamp, Option<Instant>)>,
	/// A cut asked for while no encoder was open, applied when one opens.
	pending_cut: bool,
	/// Where a live session takes its encoder from, and leaves it.
	warm: Option<warm::Slot>,
	/// This encoder's place in the session budget, taken by its owner before the first open
	/// and kept across a reopen, which closes first. Declared last, so it is released only
	/// once the encoder has dropped, and lent to each open, which hands it back.
	session: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Encoder {
	/// An encoder holding `session`, its place in the budget.
	fn new(session: Option<tokio::sync::OwnedSemaphorePermit>) -> Self {
		Self {
			session,
			..Self::default()
		}
	}

	/// Start the next frame with an IDR.
	async fn cut(&mut self) -> Result<(), Error> {
		match &mut self.open {
			Some((sink, _)) => sink.cut().await?,
			None => self.pending_cut = true,
		}
		Ok(())
	}

	/// Exclude pictures queued during open or while processing cached input.
	/// Keep the cutoff fixed afterwards so sustained overload remains visible.
	async fn encode_live(
		&mut self,
		rung: &Rung,
		frame: impl Into<Arc<moq_video::Frame>>,
		ready: Option<Instant>,
	) -> Result<(), Error> {
		let sample = match (&self.startup, ready) {
			(Startup::Opening, _) | (_, None) => {
				self.encode(rung, frame, None).await?;
				self.startup = Startup::Draining(Instant::now());
				return Ok(());
			}
			(Startup::Draining(start), Some(time)) if time < *start => None,
			(phase, Some(time)) => {
				// The first eligible picture can still wait behind pre-open work.
				// Discount only that much queueing, never a later increase.
				let queued = time.elapsed();
				let inherited = match phase {
					Startup::Live { inherited } => queued.min(*inherited),
					_ => queued,
				};
				self.startup = Startup::Live { inherited };
				Some(time.saturating_add(inherited))
			}
		};
		self.encode(rung, frame, sample).await
	}

	/// Encode one frame, at any size, reopening first if its space changed.
	///
	/// The previous encoder's tail is received ahead of the frame, in order.
	async fn encode(
		&mut self,
		rung: &Rung,
		frame: impl Into<Arc<moq_video::Frame>>,
		ready: Option<Instant>,
	) -> Result<(), Error> {
		let frame = frame.into();
		// The space the encoder will see, after it scales the frame: an unlabelled
		// source means what its own size implies, and the resize labels it so.
		// Left to the encoder's own guess, an HD frame scaled below 576 lines would
		// arrive as BT.709 at an encoder signalling BT.601 and be refused.
		let color = frame
			.surface
			.color()
			.unwrap_or_else(|| moq_video::Color::infer(frame.size()));
		if let Some((_, signalled)) = &self.open
			&& *signalled != color
		{
			let (mut sink, _) = self.open.take().expect("checked above");
			// The new parameter sets only reach a decoder on an IDR. Owed before the old encoder
			// drains, so a drain that fails still leaves the next encoder owing it.
			self.pending_cut = true;
			self.drain_sink(&mut sink).await?;
			// Closed before its replacement opens, so a switch never needs a second hardware session.
			drop(sink);
		}
		let sink = match &mut self.open {
			Some((sink, _)) => sink,
			None => {
				let idle = match &self.warm {
					Some(warm) => warm.claim().await,
					None => None,
				};
				let mut sink = match idle {
					Some((sink, signalled)) if signalled == color => sink,
					other => {
						// Closed before its replacement opens, as on a switch.
						drop(other);
						let (sink, session) = rung.encode(color, self.session.take()).await;
						self.session = session;
						sink?
					}
				};
				rung.media.rendition.opened(sink.applied());
				// Cleared only once applied: a cut that fails is still owed to the next encoder.
				if self.pending_cut {
					sink.cut().await?;
					self.pending_cut = false;
				}
				&mut self.open.insert((sink, color)).0
			}
		};
		let timestamp = frame.timestamp;
		sink.encode(frame).await?;
		self.remember(timestamp, ready);
		Ok(())
	}

	/// Pop the next encoded frame: a closed encoder's tail first, then the open one's.
	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		if let Some(encoded) = self.tail.pop_front() {
			return Ok(Some(encoded));
		}
		match &mut self.open {
			Some((sink, _)) => Ok(sink.receive()?.map(|frame| self.stamp(frame))),
			None => Ok(None),
		}
	}

	/// Leave the open encoder in the rung's slot, emptied for the next session, or close it.
	async fn park(mut self) {
		let (Some(warm), Some((mut sink, color))) = (self.warm.take(), self.open.take()) else {
			return;
		};
		let emptied = async {
			sink.flush().await?;
			while sink.receive()?.is_some() {}
			Ok::<_, moq_video::Error>(())
		};
		match emptied.await {
			Ok(()) => drop(warm.park(sink, color)),
			Err(err) => tracing::warn!(%err, "could not keep an encoder warm"),
		}
	}

	/// Ready the frames the encoder still holds.
	async fn flush(&mut self) -> Result<(), Error> {
		if let Some((mut sink, color)) = self.open.take() {
			self.drain_sink(&mut sink).await?;
			self.open = Some((sink, color));
		}
		Ok(())
	}

	async fn drain_sink(&mut self, sink: &mut moq_video::encode::Sink) -> Result<(), Error> {
		sink.flush().await?;
		while let Some(frame) = sink.receive()? {
			let encoded = self.stamp(frame);
			self.tail.push_back(encoded);
		}
		// A flush completes the submitted pictures. Forget any skipped timestamps before
		// the next group (or encoder) can reuse them.
		self.timing.clear();
		Ok(())
	}

	fn remember(&mut self, timestamp: moq_net::Timestamp, mut ready: Option<Instant>) {
		// A codec can skip either picture. Timing stays usable if every candidate was ready together.
		if self
			.timing
			.iter()
			.any(|(key, previous)| *key == timestamp && *previous != ready)
		{
			for (_, previous) in self.timing.iter_mut().filter(|(key, _)| *key == timestamp) {
				*previous = None;
			}
			ready = None;
		}
		if self.timing.len() == crate::feed::CAPACITY {
			self.timing.pop_front();
		}
		self.timing.push_back((timestamp, ready));
	}

	fn stamp(&mut self, frame: moq_video::encode::Encoded) -> Encoded {
		let ready = self
			.timing
			.iter()
			.position(|(timestamp, _)| *timestamp == frame.timestamp)
			.and_then(|i| self.timing.remove(i))
			.and_then(|(_, ready)| ready);
		Encoded { frame, ready }
	}
}

#[cfg(test)]
mod test;
