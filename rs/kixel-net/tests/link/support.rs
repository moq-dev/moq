use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Poll, Wake},
	time::Duration,
};

use kixel_net::{
	NodeId, Path,
	auth::Grant,
	clock::{Deadlines, EPOCH, Instant},
	link::{self, Accept, Attach, Attached, Config, Driver, Error, Link, Request, Service},
	route::{
		Node, NodeName,
		node::{Attr, Broadcast, Change, Claim, Filing, Gone, Output},
	},
	transport::memory::{self, Session},
};

/// A waker that says it was woken.
#[derive(Default)]
pub struct Flag(AtomicBool);

impl Flag {
	/// One that was not, and what wakes it.
	pub fn waiter() -> (Arc<Self>, kio::Waiter) {
		let flag = Arc::new(Self::default());
		(flag.clone(), kio::Waiter::new(flag.into()))
	}

	/// Whether it was woken since last asked.
	pub fn take(&self) -> bool {
		self.0.swap(false, Ordering::SeqCst)
	}
}

impl Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

struct Running {
	driver: Driver<Session>,
	flag: Arc<Flag>,
	waiter: kio::Waiter,
	due: Option<Instant>,
	ended: Option<Error>,
}

/// A clock, and the drivers it moves.
pub struct World {
	pub clock: Deadlines,
	now: Instant,
	running: Vec<Running>,
	nodes: Vec<Node>,
}

impl World {
	pub fn new() -> Self {
		let now = Instant::now();
		Self {
			clock: Deadlines::with_wall(now, EPOCH),
			now,
			running: Vec::new(),
			nodes: Vec::new(),
		}
	}

	pub fn now(&self) -> Instant {
		self.now
	}

	pub fn node(&mut self, id: u64, forwards: bool) -> Node {
		let node = Node::origin(node_id(id), forwards, self.clock.clone());
		self.nodes.push(node.clone());
		node
	}

	/// Run `driver` from here on, returning what [`Self::ended`] takes.
	pub fn drive(&mut self, driver: Driver<Session>) -> usize {
		let flag = Arc::new(Flag(AtomicBool::new(true)));
		self.running.push(Running {
			driver,
			waiter: kio::Waiter::new(flag.clone().into()),
			flag,
			due: None,
			ended: None,
		});
		self.running.len() - 1
	}

	/// Why the driver ended, if it did.
	pub fn ended(&self, driver: usize) -> Option<&Error> {
		self.running[driver].ended.as_ref()
	}

	/// Drop the driver, as a task that was cancelled does.
	pub fn cancel(&mut self, driver: usize) {
		self.running.remove(driver);
	}

	/// Poll whatever was woken or is due until nothing is.
	pub fn settle(&mut self) {
		for _ in 0..10_000 {
			if !self.step() {
				return;
			}
		}
		panic!("the links never settle");
	}

	/// Poll each driver that was woken or is due once. Returns whether any was.
	pub fn step(&mut self) -> bool {
		let _entered = self.clock.enter();
		let mut busy = false;
		for running in &mut self.running {
			let due = running.due.is_some_and(|due| due <= self.now);
			if running.ended.is_some() || !(running.flag.take() || due) {
				continue;
			}
			busy = true;
			match running.driver.poll(self.now, &running.waiter) {
				Ok(due) => running.due = due,
				Err(err) => running.ended = Some(err),
			}
		}
		busy
	}

	/// Let `time` pass, stopping wherever a driver is due.
	pub fn pass(&mut self, time: Duration) {
		let end = self.now.saturating_add(time);
		self.settle();
		while self.now < end {
			let live = self.running.iter().filter(|running| running.ended.is_none());
			let due = live.filter_map(|running| running.due).chain(self.clock.next()).min();
			self.now = due.map_or(end, |due| due.clamp(self.now, end));
			self.clock.advance(self.now);
			self.nodes.iter().for_each(Node::timeout);
			self.settle();
		}
	}

	/// Connect `client` to a server that answers as `server` says, and settle.
	pub fn link(&mut self, client: Config, server: impl FnOnce(&Request<Session>) -> Config) -> Pair {
		self.link_over(memory::Config::default(), client, server)
	}

	pub fn link_over(
		&mut self,
		transport: memory::Config,
		client: Config,
		server: impl FnOnce(&Request<Session>) -> Config,
	) -> Pair {
		let (near, far) = memory::pair(transport);
		let (client, driver) = link::connect(near, client, self.now).unwrap();
		let client_driver = self.drive(driver);
		self.settle();
		let (server, driver) = self.accept(far, server);
		let server_driver = self.drive(driver);
		self.settle();
		Pair {
			client,
			server,
			client_driver,
			server_driver,
		}
	}

	pub fn accept(
		&mut self,
		session: Session,
		config: impl FnOnce(&Request<Session>) -> Config,
	) -> (Link<Session>, Driver<Session>) {
		let request = ready(Accept::new(session).poll_request(&noop())).unwrap();
		let config = config(&request);
		request.ok(config, self.now).unwrap()
	}
}

pub struct Pair {
	pub client: Link<Session>,
	pub server: Link<Session>,
	pub client_driver: usize,
	pub server_driver: usize,
}

pub fn noop() -> kio::Waiter {
	kio::Waiter::noop()
}

#[track_caller]
pub fn ready<T>(poll: Poll<T>) -> T {
	match poll {
		Poll::Ready(value) => value,
		Poll::Pending => panic!("not ready"),
	}
}

pub fn node_id(id: u64) -> NodeId {
	NodeId::new(id).unwrap()
}

pub fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

pub fn cast(at: &str) -> Broadcast {
	(path(at), "i".parse().unwrap())
}

/// Claim `at` on `node`.
pub fn claim(node: &Node, at: &str) {
	let claim = Claim {
		min_rtt: None,
		hops: None,
		item: Attr::new(0),
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	};
	node.own(Filing::default(), cast(at), Change::Live(claim));
}

pub fn unclaim(node: &Node, at: &str) {
	node.own(Filing::default(), cast(at), Change::Ended);
}

/// Everything granted, and `services` run on nodes of their own that forward nothing.
pub fn edge(world: &mut World, services: &[Service]) -> Config {
	services
		.iter()
		.fold(Config::new().with_grant(Grant::all()), |config, service| {
			let node = world.node(rand_id(), false);
			config.with_service(*service, Attach::new(node))
		})
}

/// An ID no other node of a test takes.
pub fn rand_id() -> u64 {
	static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1000);
	NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One change to what a service serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
	/// A path, the node that claims it if the ends exchange routes, and its cost.
	Live(String, Option<NodeName>, u64),
	/// Shown still, and nothing reaches it.
	Stuck(String),
	Gone(String, Gone),
}

pub fn live(path: &str, cost: u64) -> Seen {
	Seen::Live(path.to_owned(), None, cost)
}

pub fn stuck(path: &str) -> Seen {
	Seen::Stuck(path.to_owned())
}

pub fn gone(path: &str, gone: Gone) -> Seen {
	Seen::Gone(path.to_owned(), gone)
}

/// The last change to each path in `seen`, in order of path.
pub fn last(seen: Vec<Seen>) -> Vec<Seen> {
	let path = |seen: &Seen| match seen {
		Seen::Live(path, ..) | Seen::Stuck(path) | Seen::Gone(path, _) => path.clone(),
	};
	let last: std::collections::BTreeMap<_, _> = seen.into_iter().map(|seen| (path(&seen), seen)).collect();
	last.into_values().collect()
}

/// Longer than a node shows a claim nothing reaches.
pub const LINGER: Duration = Duration::from_secs(120);

/// Serve everything `service` learned since last asked.
pub fn serve(service: &Attached<Session>) -> Vec<Seen> {
	let mut seen = Vec::new();
	while let Poll::Ready(output) = service.poll_serve(&noop()) {
		match output {
			Ok(Output::Serve {
				origin,
				path,
				identity,
				served,
				..
			}) => {
				seen.push(match served.available {
					true => Seen::Live(path.to_string(), served.named, served.cost),
					false => Seen::Stuck(path.to_string()),
				});
				service.serving(origin, &(path, identity), true);
			}
			Ok(Output::Unserve { path, gone, .. }) => seen.push(Seen::Gone(path.to_string(), gone)),
			Err(_) => break,
		}
	}
	seen
}
