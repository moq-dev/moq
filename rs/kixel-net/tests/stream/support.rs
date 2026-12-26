use std::{
	sync::Arc,
	task::{Context, Poll},
	time::Duration,
};

use bytes::Bytes;
use kio::clock::{now, sim};
use kixel_net::{
	Identity, NodeId, Path, Prefix, Prefixes,
	auth::Grant,
	link::{self, Accept, Attach, Link, Service},
	stream::{Acceptor, Claim, Config, Dial, Error, Limits, Metadata, Port, RecvStream, Role, SendStream, Switch},
	transport::{
		memory::{self, Session},
		poll::{RecvStream as _, SendStream as _},
	},
};

/// How long each hop takes, one way.
pub const HOP: Duration = Duration::from_millis(10);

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
	node: Option<NodeId>,
	role: Role,
	grant: Grant,
	root: Path,
	limits: Limits,
	cost: u64,
	bare: bool,
	moq: bool,
	late: bool,
}

impl Side {
	/// An end, or a relay that dials as one, reaching the network through a relay.
	pub fn client(switch: &Switch) -> Self {
		Self::new(switch, None, Role::Client)
	}

	/// A relay with a client across the link, of whom it says `metadata`.
	pub fn serving(switch: &Switch, metadata: Metadata) -> Self {
		Self::relay(switch, Role::Relay(Arc::new(move |_| Some(metadata.clone()))))
	}

	/// A relay with another across the link.
	pub fn mesh(switch: &Switch) -> Self {
		Self::relay(switch, Role::Mesh)
	}

	fn relay(switch: &Switch, role: Role) -> Self {
		Self::new(switch, Some(switch.node().me().relay), role)
	}

	fn new(switch: &Switch, node: Option<NodeId>, role: Role) -> Self {
		Self {
			switch: switch.clone(),
			node,
			role,
			grant: Grant::tunnel(),
			root: Path::empty(),
			limits: Limits::default(),
			cost: 1,
			bare: false,
			moq: false,
			late: false,
		}
	}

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
		self.root = path(root);
		self
	}

	pub fn limits(mut self, limits: Limits) -> Self {
		self.limits = limits;
		self
	}

	pub fn cost(mut self, cost: u64) -> Self {
		self.cost = cost;
		self
	}

	/// Leave the tunnels that arrive to the test.
	pub fn bare(mut self) -> Self {
		self.bare = true;
		self
	}

	/// Run MoQ over the link too, on a node of its own.
	pub fn moq(mut self) -> Self {
		self.moq = true;
		self
	}

	/// Run the link's own driver later than all it wakes with, as another thread may.
	pub fn late(mut self) -> Self {
		self.late = true;
		self
	}

	fn config(&self) -> link::Config {
		// What a client claims and dials enters the network here, and nothing else does.
		let attach = Attach::new(self.switch.node().clone())
			.with_root(self.root.clone())
			.with_local(matches!(self.role, Role::Relay(_)));
		let mut config = link::Config::new()
			.with_grant(self.grant.clone())
			.with_cost(self.cost)
			.with_service(Service::Stream, attach);
		if self.moq {
			let (switch, _) = Switch::new(self.node, now());
			config = config.with_service(Service::Moq, Attach::new(switch.node().clone()));
		}
		match self.node {
			Some(node) => config.with_node(node),
			None => config,
		}
	}

	/// Link through `session`, saying the first word.
	pub fn dialing(self, session: Session) -> End {
		let (link, driver) = link::connect(session, self.config(), now()).unwrap();
		self.run(link, driver)
	}

	/// Link through `session`, once the other end said the first word.
	pub async fn listening(self, session: Session) -> End {
		let request = Accept::new(session).request().await.unwrap();
		let (link, driver) = request.ok(self.config(), now()).unwrap();
		self.run(link, driver)
	}

	fn run(self, link: Link<Session>, driver: link::Driver<Session>) -> End {
		match self.late {
			true => sim::spawn(run_late(driver)),
			false => sim::spawn(async move { drop(driver.run().await) }),
		};
		let config = Config::new(self.role).with_limits(self.limits);
		let service = link.service(Service::Stream).unwrap();
		let (port, driver) = self.switch.attach(&service, config, now()).unwrap();
		if !self.bare {
			sim::spawn(driver.run());
		}
		End { link, port }
	}
}

/// Whether a driver was woken since [`run_late`] last polled it.
#[derive(Default)]
struct Wake(kio::Shared<bool>);

impl std::task::Wake for Wake {
	fn wake(self: Arc<Self>) {
		*self.0.lock() = true;
	}
}

/// Poll `driver` only a moment after whatever wakes it, until the link closes.
async fn run_late(mut driver: link::Driver<Session>) {
	loop {
		let wake = Arc::new(Wake::default());
		let waker = wake.clone().into();
		let mut park = kio::Park::default();
		let polled = park.poll(&Context::from_waker(&waker), |waiter| {
			match driver.poll(now(), waiter) {
				Ok(_) => Poll::Pending,
				Err(_) => Poll::Ready(()),
			}
		});
		if polled.is_ready() {
			return;
		}
		// Its timers are all far longer than this. Only a wake ends it early, never the extra poll
		// `KIO_SIM_PROBE=1` makes.
		let woken = kio::wait(|waiter| {
			let woken = wake.0.poll(waiter, |woken| match **woken {
				true => Poll::Ready(()),
				false => Poll::Pending,
			});
			woken.map(drop)
		});
		let _ = kio::clock::timeout(HOP, woken).await;
		kio::clock::sleep(HOP / 10).await;
	}
}

/// One end of a running link.
pub struct End {
	pub link: Link<Session>,
	pub port: Port,
}

/// Link two ends, `dialer`'s first.
pub async fn connect(dialer: Side, listener: Side) -> (End, End) {
	let mut transport = memory::Config::default();
	transport.latency = HOP;
	connect_over(transport, dialer, listener).await
}

pub async fn connect_over(transport: memory::Config, dialer: Side, listener: Side) -> (End, End) {
	let (near, far) = memory::pair(transport);
	(dialer.dialing(near), listener.listening(far).await)
}

pub fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

pub fn prefixes(prefixes: &[&str]) -> Prefixes {
	prefixes
		.iter()
		.map(|prefix| prefix.parse::<Prefix>().unwrap())
		.collect()
}

pub fn identity(name: &str) -> Identity {
	name.parse().unwrap()
}

/// Who a relay says dialed.
pub fn who(name: &str) -> Metadata {
	Metadata::new([("user", name)]).unwrap()
}

/// Accept at `prefix`, under an Identity of the same name.
pub fn accept(switch: &Switch, prefix: &str) -> Acceptor {
	let name = match prefix {
		"" => "root",
		prefix => prefix,
	};
	switch
		.accept(Claim::new(path(prefix)).with_identity(identity(name)))
		.unwrap()
}

pub fn dial(at: &str) -> Dial {
	Dial::new(path(at)).with_protocol("test")
}

/// The default limits, but for these.
pub fn limits(tunnels: usize, buffer: usize) -> Limits {
	let mut limits = Limits::default();
	limits.tunnels = tunnels;
	limits.buffer = buffer;
	limits
}

pub async fn write(send: &mut SendStream, text: &str) {
	write_all(send, Bytes::copy_from_slice(text.as_bytes())).await.unwrap();
}

pub async fn write_all(send: &mut SendStream, mut bytes: Bytes) -> Result<(), Error> {
	while !bytes.is_empty() {
		send.write_buf(&mut bytes).await?;
	}
	Ok(())
}

/// The next `len` bytes, as text.
pub async fn read(recv: &mut RecvStream, len: usize) -> String {
	let mut text = Vec::new();
	while text.len() < len {
		let chunk = recv.read_chunk(len - text.len()).await.unwrap();
		text.extend_from_slice(&chunk.expect("the stream ended early"));
	}
	String::from_utf8(text).unwrap()
}

/// Everything up to the end of the stream.
pub async fn read_all(recv: &mut RecvStream) -> Result<Vec<u8>, Error> {
	let mut bytes = Vec::new();
	while let Some(chunk) = recv.read_chunk(usize::MAX).await? {
		bytes.extend_from_slice(&chunk);
	}
	Ok(bytes)
}

/// Answer every tunnel with what it sends.
pub fn echo(acceptor: Acceptor) -> sim::JoinHandle<()> {
	sim::spawn(async move {
		loop {
			let (mut send, mut recv) = acceptor.accept().await.accept();
			sim::spawn(async move {
				while let Ok(Some(chunk)) = recv.read_chunk(usize::MAX).await {
					if write_all(&mut send, chunk).await.is_err() {
						return;
					}
				}
				let _ = send.finish();
			});
		}
	})
}
