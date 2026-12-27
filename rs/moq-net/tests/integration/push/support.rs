use std::{sync::Arc, time::Duration};

use kio::clock::{now, sim};
use kixel_net::{
	Prefix, Prefixes,
	auth::Grant,
	link::{self, Accept, Attach, Link, Service},
	stream::{Metadata, Role},
	transport::{
		memory::{self, Session},
		poll::Boxable,
	},
};
use moq_net::{
	Identity, NodeId, Path, Timestamp, broadcast,
	frame::Frame,
	group,
	link::push::{Claim, Limits, Listener, Offer, Port, Publish, Subscriber, Switch, Tune},
	track::{self, Order},
};

/// How long each hop takes, one way.
pub const HOP: Duration = Duration::from_millis(10);

/// Run a test, failing one that waits for what never comes: the timers of its switches tick on, so
/// the clock does not notice for itself.
pub fn run(test: impl Future<Output = ()> + 'static) {
	sim::run(async {
		let done = kio::clock::timeout(Duration::from_secs(60), test).await;
		done.expect("the test is stuck");
	});
}

/// Long enough for claims to cross every hop of a test.
pub async fn settle() {
	kio::clock::sleep(HOP * 20).await;
}

/// A relay's switch.
pub fn relay(id: u64) -> Switch {
	switch(Some(id))
}

/// The switch of an end that forwards nothing.
pub fn end() -> Switch {
	switch(None)
}

fn switch(id: Option<u64>) -> Switch {
	let (switch, timers) = Switch::new(id.map(|id| NodeId::new(id).unwrap()), now());
	sim::spawn(timers.run());
	switch
}

/// One end of a link to be.
pub struct Side {
	switch: Switch,
	attach: Attach,
	node: Option<NodeId>,
	role: Role,
	grant: Grant,
	limits: Limits,
	cost: u64,
}

impl Side {
	/// An end, which reaches the network through a relay.
	pub fn client(switch: &Switch) -> Self {
		Self::new(switch, None, Role::Client)
	}

	/// A relay with a client across the link, whose claims enter the network here and of whom it knows
	/// nothing.
	pub fn serving(switch: &Switch) -> Self {
		Self::naming(switch, Metadata::default())
	}

	/// [`Self::serving`] a client that `metadata` names.
	pub fn naming(switch: &Switch, metadata: Metadata) -> Self {
		let role = Role::Relay(Arc::new(move |_| Some(metadata.clone())));
		let mut side = Self::mesh(switch).role(role);
		side.attach = side.attach.with_local(true);
		side
	}

	/// A relay with another across the link.
	pub fn mesh(switch: &Switch) -> Self {
		Self::new(switch, Some(switch.node().me().relay), Role::Mesh)
	}

	fn new(switch: &Switch, node: Option<NodeId>, role: Role) -> Self {
		Self {
			switch: switch.clone(),
			attach: Attach::new(switch.node().clone()),
			node,
			role,
			grant: Grant::all(),
			limits: Limits::default(),
			cost: 1,
		}
	}

	/// Be this to the other end instead.
	pub fn role(mut self, role: Role) -> Self {
		self.role = role;
		self
	}

	/// Grant the other end only this.
	pub fn grant(mut self, grant: Grant) -> Self {
		self.grant = grant;
		self
	}

	/// Start the other end's paths here.
	pub fn root(mut self, root: &str) -> Self {
		self.attach = self.attach.with_root(path(root));
		self
	}

	pub fn limits(mut self, edit: impl FnOnce(&mut Limits)) -> Self {
		edit(&mut self.limits);
		self
	}

	pub fn cost(mut self, cost: u64) -> Self {
		self.cost = cost;
		self
	}

	pub fn config(&self) -> link::Config {
		let config = link::Config::new()
			.with_grant(self.grant.clone())
			.with_cost(self.cost)
			.with_service(Service::MoqPush, self.attach.clone());
		match self.node {
			Some(node) => config.with_node(node),
			None => config,
		}
	}

	pub fn run<S: Boxable>(self, link: Link<S>, driver: link::Driver<S>) -> End<S> {
		sim::spawn(async move { drop(driver.run().await) });
		let (port, driver) = (self.switch).attach(&link, self.role, self.limits, now()).unwrap();
		sim::spawn(driver.run());
		End { link, port }
	}
}

/// One end of a running link.
pub struct End<S: Boxable = Session> {
	pub link: Link<S>,
	pub port: Port,
}

/// Link two ends, `dialer`'s first.
pub async fn connect(dialer: Side, listener: Side) -> (End, End) {
	connect_over(transport(), dialer, listener).await
}

pub fn transport() -> memory::Config {
	let mut transport = memory::Config::default();
	transport.latency = HOP;
	transport
}

pub async fn connect_over(transport: memory::Config, dialer: Side, listener: Side) -> (End, End) {
	connect_pair(memory::pair(transport), dialer, listener).await
}

pub async fn connect_pair<S: Boxable>((near, far): (S, S), dialer: Side, listener: Side) -> (End<S>, End<S>) {
	let (link, driver) = link::connect(near, dialer.config(), now()).unwrap();
	let dialed = dialer.run(link, driver);
	let request = Accept::new(far).request().await.unwrap();
	let (link, driver) = request.ok(listener.config(), now()).unwrap();
	(dialed, listener.run(link, driver))
}

pub fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

pub fn prefixes(prefixes: &[&str]) -> Prefixes {
	(prefixes.iter()).map(|at| at.parse::<Prefix>().unwrap()).collect()
}

pub fn identity(name: &str) -> Identity {
	name.parse().unwrap()
}

pub fn who(user: &str) -> Metadata {
	Metadata::new([("user", user)]).unwrap()
}

/// Listen at `prefix`, under an Identity of `name`.
pub fn listen(switch: &Switch, prefix: &str, name: &str) -> Listener {
	switch
		.listen(Claim::new(path(prefix)).with_identity(identity(name)))
		.unwrap()
}

/// A track of `name` at `at`, whose publisher is called `who`.
pub fn offer(at: &str, name: &str, who: &str) -> Offer {
	Offer::new(path(at), name).with_identity(identity(who))
}

/// Everything, however old, and in order.
pub fn all() -> Tune {
	Tune::default().with_max_delay(None).with_order(Order::Ascending)
}

/// A track that keeps all of its groups.
pub fn track(name: &str) -> track::Producer {
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	broadcast::Info::new().produce().create_track(name, info).unwrap()
}

/// One whose groups `switch` gives up on time.
pub fn timed(switch: &Switch, name: &str) -> track::Producer {
	let mut broadcast = broadcast::Info::new();
	broadcast.pool = switch.pool().clone();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	broadcast.produce().create_track(name, info).unwrap()
}

/// Append a finished group at `ms` that holds `text`.
pub fn append(track: &track::Producer, ms: u64, text: &str) {
	let group = open(track, ms, text);
	group.finish().unwrap();
}

/// Append a group at `ms` that starts with `text`.
pub fn open(track: &track::Producer, ms: u64, text: &str) -> group::Producer {
	let at = Timestamp::from_millis(ms).unwrap();
	track.append_group(Frame::new(at, text.as_bytes().to_vec())).unwrap()
}

pub async fn publish(switch: &Switch, offer: Offer, track: &track::Producer) -> Publish {
	switch.publish(&offer, track).await.unwrap()
}

/// The next group whole, as its start and frames, or `None` at the end of the track.
pub async fn next(track: &mut Subscriber) -> Option<(u64, String)> {
	let mut group = track.recv_group().await.unwrap()?;
	let mut text = String::new();
	while let Some(frame) = group.read_frame().await.unwrap() {
		text.push_str(std::str::from_utf8(&frame.payload).unwrap());
	}
	Some((group.start, text))
}

pub async fn rest(track: &mut Subscriber) -> Vec<(u64, String)> {
	let mut groups = Vec::new();
	while let Some(group) = next(track).await {
		groups.push(group);
	}
	groups
}

pub fn group(at: u64, text: &str) -> (u64, String) {
	(at, text.to_owned())
}
