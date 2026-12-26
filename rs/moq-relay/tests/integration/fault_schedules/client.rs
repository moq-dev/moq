//! The clients: each broadcast's publisher, and its three kinds of reader.

use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet},
	net::SocketAddr,
	pin::Pin,
	rc::Rc,
	time::Duration,
};

use futures_channel::oneshot;
use futures_util::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use moq_net::{
	Timescale, Timestamp, broadcast,
	frame::Frame,
	origin,
	track::{Info, Item, Order, Range, Start, Subscription},
};

use super::{
	BUDGET, DRAIN, EVENTS, FRAMES, INTERVAL, LATE,
	ledger::{Publication, payload, read_whole},
	schedule::{Client, Role},
	world::{World, now, sleep_until},
};

const TRACK: &str = "media";
/// How long a reader waits before asking again for what a fault took.
const RETRY: Duration = Duration::from_millis(100);

/// What a reader of old groups asks for them at, so its backlog yields to a live reader's edge
/// where they share a link.
const CATCH_UP: i8 = -1;

/// How a client leaves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stop {
	/// Its host is gone: nothing it says is heard.
	Vanish,
	/// The run is over.
	End,
}

/// A client in its slot.
pub struct Slot {
	pub addr: SocketAddr,
	stop: oneshot::Sender<Stop>,
	stopped: oneshot::Receiver<()>,
}

impl Slot {
	pub fn start(world: Rc<World>, client: Client, addr: SocketAddr) -> Self {
		let (stop, stopping) = oneshot::channel();
		let (done, stopped) = oneshot::channel();
		drop(kio::clock::sim::spawn(async move {
			match client.role {
				Role::Publisher => publish(&world, client, addr, stopping).await,
				_ => Reader::new(&world, client).run(addr, stopping).await,
			}
			let _ = done.send(());
		}));
		Self { addr, stop, stopped }
	}

	/// Resolves once the client is gone and everything it held let go.
	pub async fn stop(self, how: Stop) {
		let _ = self.stop.send(how);
		self.stopped.await.expect("the client stops");
	}
}

fn path(client: Client) -> String {
	format!("live/{}", client.broadcast)
}

/// An origin that keeps everything written to it, so only relays lose content.
fn origin() -> origin::Producer {
	let mut config = origin::Config::default();
	config.pool = moq_net::cache::Pool::unbounded();
	moq_tokio::origin::spawn_config(config)
}

/// Dial until a first session is up, as an app starting up does, then require the connection
/// to outlast every fault by itself.
async fn stay_connected(
	client: moq_tokio::Client,
	url: url::Url,
	held: &RefCell<Option<moq_tokio::Connection>>,
) -> std::convert::Infallible {
	let connection = loop {
		match client.connect(url.clone()).await {
			Ok(connection) => break connection,
			Err(_) => kio::clock::sleep(RETRY).await,
		}
	};
	*held.borrow_mut() = Some(connection.clone());
	let ended = connection.closed().await;
	kio::clock::sim::fail(format_args!("an established client gave up on its relay: {ended:?}"))
}

async fn publish(world: &World, client: Client, addr: SocketAddr, stopping: oneshot::Receiver<Stop>) {
	let origin = origin();
	let route = origin.route(path(client), Default::default()).expect("route");
	let publication = world.ledger.publish(client.broadcast, route.identity());
	let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
	let track = route.broadcast().create_track(TRACK, info).expect("create track");
	route.announce().expect("announce");
	let (dialer, url) = world.dialer(client, addr);
	let connection = RefCell::new(None);

	let write = async {
		loop {
			// On the interval, so a broadcast's groups never share a key across publishers.
			let key = (now().as_millis() / INTERVAL.as_millis() + 1) * INTERVAL.as_millis();
			let key = key as u64;
			sleep_until(Duration::from_millis(key)).await;
			let mut group = None;
			for frame in 0..FRAMES {
				let at = key + frame as u64 * SPACING.as_millis() as u64;
				sleep_until(Duration::from_millis(at)).await;
				let frame = Frame::new(Timestamp::from_millis(at).unwrap(), payload(publication, key, frame));
				match &mut group {
					None => {
						group = Some(track.append_group(frame).expect("append group"));
						world.ledger.wrote(publication, key, false);
					}
					Some(group) => group.write_frame(frame).expect("write frame"),
				}
			}
			group.expect("a group has frames").finish().expect("finish group");
			world.ledger.wrote(publication, key, true);
		}
	};
	let how = tokio::select! {
		biased;
		how = stopping => how.expect("the run stops its clients"),
		_ = stay_connected(dialer.with_publisher(&origin), url, &connection) => unreachable!(),
		() = write => unreachable!(),
	};
	if how == Stop::End {
		// A group cut short ends the track unfinished, so only a whole one is the last.
		world.ledger.finish(publication);
		let _finished = track.finish().expect("finish track");
		kio::clock::sleep(LATE).await;
	}
}

/// Frames start this far apart, so each group spans over half its interval.
const SPACING: Duration = Duration::from_millis(INTERVAL.as_millis() as u64 * 3 / 5 / (FRAMES as u64 - 1));

/// One client reading a broadcast through whatever serves it.
struct Reader<'a> {
	world: &'a World,
	client: Client,
	/// The broadcast it reads now.
	broadcast: RefCell<Option<broadcast::Consumer>>,
	/// The groups it read whole.
	got: RefCell<BTreeSet<(Publication, u64)>>,
}

/// A group settling, with the key that failed.
type Settling<'a> = FuturesUnordered<Pin<Box<dyn Future<Output = Result<u64, (u64, moq_net::Error)>> + 'a>>>;

impl<'a> Reader<'a> {
	fn new(world: &'a World, client: Client) -> Self {
		Self {
			world,
			client,
			broadcast: Default::default(),
			got: Default::default(),
		}
	}

	async fn run(self, addr: SocketAddr, stopping: oneshot::Receiver<Stop>) {
		let origin = origin();
		let (dialer, url) = self.world.dialer(self.client, addr);
		let connection = RefCell::new(None);
		let how = tokio::select! {
			biased;
			how = stopping => how.expect("the run stops its clients"),
			_ = stay_connected(dialer.with_subscriber(origin.clone()), url, &connection) => unreachable!(),
			() = self.follow(&origin) => unreachable!(),
		};
		if how == Stop::End && self.client.role == Role::Fetch {
			let missing = self.world.ledger.missing(self.client.broadcast, &self.got.borrow());
			kio::sim_always!(
				missing.is_empty(),
				"a fetching reader gets every group still served",
				"{:?} lacks {missing:?}",
				self.client
			);
		}
		// The session's end closes what it fed, though the reader still holds it.
		drop(connection);
		if let Some(broadcast) = self.broadcast.take() {
			let closed = kio::clock::timeout(LATE, broadcast.closed()).await;
			kio::sim_always!(
				closed.is_ok(),
				"a session's end closes its broadcasts",
				"{:?}",
				self.client
			);
		}
	}

	/// Read the broadcast from each identity serving it in turn, forever.
	async fn follow(&self, origin: &origin::Producer) {
		let mut following = origin.consume().follow(path(self.client), None).expect("follow");
		let mut next = following.available().await;
		loop {
			let Ok(Some(broadcast)) = next else {
				tracing::info!(target: EVENTS, reader = ?self.client, "unavailable");
				kio::sim_sometimes!(matches!(next, Ok(None)), "a broadcast went offline");
				next = following.available().await;
				continue;
			};
			let publication = self
				.world
				.ledger
				.find(self.client.broadcast, broadcast.info().identity.as_ref());
			tracing::info!(target: EVENTS, reader = ?self.client, ?publication, "available");
			*self.broadcast.borrow_mut() = Some(broadcast.clone());
			next = tokio::select! {
				biased;
				next = following.available() => next,
				() = self.read(&broadcast, publication) => unreachable!(),
			};
		}
	}

	/// Read `broadcast` until dropped, subscribing again whenever the track fails.
	async fn read(&self, broadcast: &broadcast::Consumer, publication: Publication) {
		loop {
			let ended = async {
				let track = broadcast.track(TRACK)?;
				match self.client.role {
					Role::Publisher => unreachable!("a publisher reads nothing"),
					Role::Live => self.live(&track, publication).await,
					Role::Ordered => self.ordered(&track, publication).await,
					Role::Fetch => self.fetch(&track, publication).await,
				}
			}
			.await;
			let ended: Result<(), moq_net::Error> = ended;
			if ended.is_ok() {
				kio::sim_always!(
					self.world.ledger.finished(publication),
					"a track ends only once its publisher ends it",
					"{:?} of {publication:?}",
					self.client
				);
				kio::sim_sometimes!("a reader saw its track end");
				return std::future::pending().await;
			}
			tracing::info!(target: EVENTS, reader = ?self.client, ?publication, ?ended, "failed");
			kio::clock::sleep(RETRY).await;
		}
	}

	fn whole(&self, publication: Publication, key: u64) {
		self.got.borrow_mut().insert((publication, key));
		self.world.ledger.read(self.client, publication, key);
	}

	/// Follow the live edge, and hold the track to its budget: once a group's successor has
	/// been here for [`BUDGET`], nothing more of the group is sent, though what already was may
	/// still wait out a full queue for [`DRAIN`]. A group cut by a dead session starts over on the next.
	async fn live(&self, track: &moq_net::track::Consumer, publication: Publication) -> Result<(), moq_net::Error> {
		let join = Range::from(Start::Live {
			min: None,
			max: Some(BUDGET),
		});
		let mut groups = track.subscribe(Subscription::default().with_ranges([join])).await?;
		let mut arrived = BTreeMap::new();
		let mut settling = Settling::new();
		let mut ended = false;
		loop {
			tokio::select! {
				biased;
				Some(settled) = settling.next() => {
					let Ok(key) = settled else { continue };
					self.whole(publication, key);
					let superseded = arrived.range(key + 1..).map(|(_, &at)| at).min();
					let late = superseded.map(|at| now() - at).unwrap_or_default();
					kio::sim_always!(
						late <= BUDGET + DRAIN + SWEEP || self.world.severed(),
						"a superseded group expires",
						"{:?}: {publication:?} group {key} arrived {late:?} after its successor",
						self.client
					);
				}
				group = groups.recv_group(), if !ended => match group? {
					Some(group) => {
						arrived.insert(group.start, now());
						settling.push(Box::pin(read_whole(group, publication)));
					}
					None => ended = true,
				},
				else => return Ok(()),
			}
		}
	}

	/// Read every group from the first in key order, each one written accounted for: read,
	/// reported as a gap, or still owed when the track failed.
	async fn ordered(&self, track: &moq_net::track::Consumer, publication: Publication) -> Result<(), moq_net::Error> {
		let all = Range::ALL.with_order(Order::Ascending).with_priority(CATCH_UP);
		let every = Subscription::default().with_ranges([all]);
		let mut groups = track.subscribe(every).await?.ordered();
		let mut next = 0;
		let mut gaps: Vec<std::ops::Range<u64>> = Vec::new();
		// Groups passed over without a gap. A failed track still hands out what it holds, then
		// its error at once, so nothing else may follow.
		let mut unheard = Vec::new();
		loop {
			let item = match unheard.is_empty() {
				true => Some(groups.next_item().await),
				false => groups.next_item().now_or_never(),
			};
			kio::sim_always!(
				unheard.is_empty() || matches!(item, Some(Err(_) | Ok(Some(Item::Group(_))))),
				"an ordered reader misses no group silently",
				"{:?}: {publication:?} is past {unheard:?}",
				self.client
			);
			let Some(item) = item.expect("either branch resolved")? else {
				return Ok(());
			};
			match item {
				Item::Group(group) => {
					let key = group.start;
					kio::sim_always!(
						key >= next,
						"an ordered reader never goes back",
						"{:?}: {publication:?} group {key} after {next}",
						self.client
					);
					unheard.extend(
						(self.world.ledger.keys(publication, next..key).into_iter())
							.filter(|key| !gaps.iter().any(|gap| gap.contains(key))),
					);
					next = key + 1;
					gaps.clear();
					if read_whole(group, publication).await.is_ok() {
						self.whole(publication, key);
					}
				}
				Item::Gap { range, .. } => {
					gaps.push(range);
				}
				_ => {}
			}
		}
	}

	/// Follow the newest group only, fetching each one below it until all are read.
	async fn fetch(&self, track: &moq_net::track::Consumer, publication: Publication) -> Result<(), moq_net::Error> {
		let mut groups = track.subscribe(None).await?;
		let mut claimed = BTreeSet::new();
		let mut settling = Settling::new();
		let mut ended = false;
		let fetch = |key: u64, wait: Duration| async move {
			kio::clock::sleep(wait).await;
			let catch_up = moq_net::group::Fetch::default().with_priority(CATCH_UP);
			let group = track.fetch_group(key, catch_up).await.map_err(|err| (key, err))?;
			let key = read_whole(group, publication).await?;
			kio::sim_sometimes!("a missed group was fetched");
			Ok(key)
		};
		loop {
			tokio::select! {
				biased;
				Some(settled) = settling.next() => match settled {
					Ok(key) => self.whole(publication, key),
					Err((key, _)) => settling.push(Box::pin(fetch(key, RETRY))),
				},
				group = groups.recv_group(), if !ended => match group? {
					Some(group) => {
						for key in self.world.ledger.keys(publication, 0..group.start) {
							if claimed.insert(key) && !self.got.borrow().contains(&(publication, key)) {
								settling.push(Box::pin(fetch(key, Duration::ZERO)));
							}
						}
						if claimed.insert(group.start) {
							settling.push(Box::pin(read_whole(group, publication)));
						}
					}
					None => ended = true,
				},
				else => return Ok(()),
			}
		}
	}
}

/// How late past its budget a group may still be judged: the cache's sweep tick.
const SWEEP: Duration = Duration::from_millis(200);
