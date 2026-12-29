use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicU64, Ordering},
};

use moq_net::{
	bandwidth::Rate,
	transport::{memory, poll},
};

use super::*;

/// A monitor can run on another thread as soon as Shared releases its write lock,
/// before the policy returns the queued Offline(None).
#[kio::test]
async fn retiring_the_serving_predecessor_is_one_publication() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (client, server) = moq_net::transport::memory::pair(config);
	let now = kio::clock::now();
	let dial = moq_net::Client::new().with_versions(version.into());
	let serve = moq_net::Server::new().with_versions(version.into());
	let (session, _server) = futures_util::future::join(
		async {
			let (session, driver) = dial.connect(now, client).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(now, server).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		},
	)
	.await;
	let shared = tests::shared();
	let monitor = Monitor {
		state: shared.state.consume(),
		last_presence: Default::default(),
	};
	shared.connected(
		&session,
		crate::client::DialInfo {
			transport: crate::Transport::Quic,
			identity: None,
			watch: None,
		},
		None,
	);
	shared.migrating(&session, now);
	assert!(matches!(monitor.state().phase, Phase::Migrating { .. }));
	session.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
	shared.retired();
	assert!(matches!(monitor.state().phase, Phase::Disconnected { .. }));
	assert!(monitor.snapshot().is_none());
	assert_eq!(monitor.presence().sessions_ended, 1);
}

/// One end of an in-memory link whose send estimate the test sets.
struct Rated {
	inner: memory::Session,
	rate: Arc<AtomicU64>,
}

struct Estimate(u64);

impl moq_net::transport::Metrics for Estimate {
	fn estimated_send_rate(&self) -> Option<Rate> {
		Some(Rate::from_bps(self.0))
	}
}

impl poll::Session for Rated {
	type SendStream = <memory::Session as poll::Session>::SendStream;
	type RecvStream = <memory::Session as poll::Session>::RecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		self.inner.poll_accept_uni(waiter)
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		self.inner.poll_accept_bi(waiter)
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<Self::SendStream, Self::Error>> {
		self.inner.poll_open_uni(waiter, options)
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		self.inner.poll_open_bi(waiter, options)
	}

	fn send_group(&self, priority: i64) -> Option<poll::Ungrouped> {
		self.inner.send_group(priority)
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Result<(), Self::Error> {
		self.inner.send_datagram_buf(payload, options)
	}

	fn poll_datagram_ready(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_datagram_ready(waiter, options)
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<bytes::Bytes, Self::Error>> {
		self.inner.poll_recv_datagram(waiter)
	}

	fn max_datagram_size(&self) -> usize {
		self.inner.max_datagram_size()
	}

	fn protocol(&self) -> Option<&str> {
		self.inner.protocol()
	}

	fn address(&self) -> moq_net::transport::Address {
		self.inner.address()
	}

	fn close(&self, code: u32, reason: &str) {
		self.inner.close(code, reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		self.inner.poll_closed(waiter)
	}

	fn metrics(&self) -> impl moq_net::transport::Metrics {
		Estimate(self.rate.load(Ordering::SeqCst))
	}
}

/// The connection's send estimate follows the session serving: one it left keeps updating it for
/// as long as it serves, a replacement takes over once it establishes, and the one left gives it
/// again when that replacement closes.
#[tokio::test(start_paused = true)]
async fn the_send_estimate_follows_the_serving_session() {
	const WAIT: Duration = Duration::from_secs(120);
	// Marks no initial set, so the session left lasts its whole window under a replacement.
	let version: Version = "moq-lite-04".parse().unwrap();
	let config = crate::connect::Config {
		version: vec![version],
		..Default::default()
	};
	let mut client = config
		.init(Default::default())
		.unwrap()
		.with_subscriber(crate::origin::spawn());
	let rates: [Arc<AtomicU64>; 2] = [1_000_000, 5_000_000].map(|rate| Arc::new(AtomicU64::new(rate)));
	let (accepted, mut servers) = tokio::sync::mpsc::unbounded_channel();
	// The first dial falls back to WebSocket. Every later one fails until `up`.
	let up = Arc::new(AtomicBool::new(false));
	let dialed = AtomicBool::new(false);
	client.dialer = Some(Arc::new({
		let (rates, up) = (rates.clone(), up.clone());
		move |_: crate::connect::Addr, moq: moq_net::Client, _| {
			let first = !dialed.swap(true, Ordering::SeqCst);
			let rate = rates[usize::from(!first)].clone();
			let (accepted, up) = (accepted.clone(), up.clone());
			Box::pin(async move {
				if !first && !up.load(Ordering::SeqCst) {
					return Err(Error::ConnectFailed);
				}
				let mut config = memory::Config::default();
				config.protocol = Some(version.alpn().to_string());
				let (inner, server) = memory::pair(config);
				let now = moq_net::clock::Instant::now();
				let serve = moq_net::Server::new().with_versions(version.into());
				let ((session, driver), (server, serving)) =
					tokio::try_join!(moq.connect(now, Rated { inner, rate }), serve.accept(now, server))?;
				tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
				tokio::spawn(crate::runtime::boxed(moq_net::clock::run(serving)));
				accepted.send(server).unwrap();
				let transport = match first {
					true => crate::Transport::WebSocket,
					false => crate::Transport::Quic,
				};
				Ok(crate::client::Dialed::new(session, transport, None))
			})
		}
	}));
	// The probe reaches a peer that never answers the MoQ handshake.
	let held = Arc::new(std::sync::Mutex::new(Vec::new()));
	client.prober = Some(Arc::new(move |_: crate::connect::Addr| {
		let held = held.clone();
		Box::pin(async move {
			let (client, server) = tests::qmux_pair().await;
			held.lock().unwrap().push(server);
			Ok(client)
		})
	}));

	let url = "https://estimates.test/".parse::<url::Url>().unwrap();
	let connection = kio::clock::timeout(WAIT, client.connect(url)).await.unwrap().unwrap();
	let _first = servers.recv().await.unwrap();
	let mut estimate = connection.send_bandwidth();
	let mut reads = async |bps| {
		kio::clock::timeout(
			WAIT,
			kio::wait(|waiter| {
				while estimate.peek() != Some(Rate::from_bps(bps)) {
					std::task::ready!(estimate.poll_changed(waiter)).unwrap();
				}
				Poll::Ready(())
			}),
		)
		.await
		.unwrap_or_else(|_| panic!("never read {bps}: {:?}", estimate.peek()));
	};
	reads(1_000_000).await;

	let monitor = connection.monitor();
	let reaches = async |wanted: fn(&Phase) -> bool| {
		let mut watch = monitor.watch();
		let mut state = watch.current();
		while !wanted(&state.phase) {
			state = kio::clock::timeout(WAIT, watch.changed()).await.unwrap().unwrap();
		}
	};
	reaches(|phase| matches!(phase, Phase::Migrating { .. })).await;
	kio::clock::sleep(Duration::from_secs(30)).await;
	rates[0].store(2_000_000, Ordering::SeqCst);
	reads(2_000_000).await;

	up.store(true, Ordering::SeqCst);
	reads(5_000_000).await;
	assert_eq!(connection.connects(), 2);

	rates[0].store(3_000_000, Ordering::SeqCst);
	let second = servers.recv().await.unwrap();
	second.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	up.store(false, Ordering::SeqCst);
	reads(3_000_000).await;
	assert_eq!(connection.live().unwrap().transport, crate::Transport::WebSocket);
}

/// What each dial of [`dialable`] reached: its URL, and the server's session unless it hangs.
type Dialed = tokio::sync::mpsc::UnboundedReceiver<(url::Url, Option<moq_net::Session>)>;

/// A client whose every dial connects in memory, except that `hangs.test` never answers.
fn dialable() -> (Client, Dialed) {
	let version: Version = "moq-lite-07".parse().unwrap();
	let config = crate::connect::Config {
		version: vec![version],
		..Default::default()
	};
	let mut client = config.init(Default::default()).unwrap();
	let (dialed, dials) = tokio::sync::mpsc::unbounded_channel();
	client.dialer = Some(Arc::new(move |addr: crate::connect::Addr, moq: moq_net::Client, _| {
		let dialed = dialed.clone();
		Box::pin(async move {
			let hangs = addr.url().host_str() == Some("hangs.test");
			let mut config = memory::Config::default();
			config.protocol = Some(version.alpn().to_string());
			let (client, server) = memory::pair(config);
			let now = moq_net::clock::Instant::now();
			let serve = moq_net::Server::new().with_versions(version.into());
			if hangs {
				dialed.send((addr.url().clone(), None)).unwrap();
				std::future::pending::<()>().await;
			}
			let (session, server) = tokio::try_join!(
				async {
					let (session, driver) = moq.connect(now, client).await?;
					tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
					Ok::<_, moq_net::Error>(session)
				},
				async {
					let (session, driver) = serve.accept(now, server).await?;
					tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
					Ok(session)
				}
			)?;
			dialed.send((addr.url().clone(), Some(server))).unwrap();
			Ok(crate::client::Dialed::new(session, crate::Transport::Quic, None))
		})
	}));
	(client, dials)
}

/// New addresses reach the loop at any point: before its first dial, while a session serves, and
/// during a dial, which gives way to them. A session whose address stays listed is left alone.
#[tokio::test(start_paused = true)]
async fn set_addrs_moves_the_loop() {
	const WAIT: Duration = Duration::from_secs(120);
	let url = |name: &str| -> url::Url { format!("https://{name}.test/").parse().unwrap() };
	let (client, mut dials) = dialable();

	let connecting = client.connect(url("replaced"));
	connecting.set_addrs(url("first")).unwrap();
	let connection = kio::clock::timeout(WAIT, connecting).await.unwrap().unwrap();
	let (first, _first) = dials.recv().await.unwrap();
	assert_eq!(first, url("first"));

	connection
		.set_addrs(Addrs::new(url("first")).or(url("fallback")))
		.unwrap();
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert!(dials.try_recv().is_err(), "left an address still listed");

	connection.set_addrs(url("hangs")).unwrap();
	let (hangs, _) = kio::clock::timeout(WAIT, dials.recv()).await.unwrap().unwrap();
	assert_eq!(hangs, url("hangs"));
	assert_eq!(connection.connects(), 1);
	assert!(connection.live().is_some(), "stopped serving before a replacement did");

	connection.set_addrs(url("second")).unwrap();
	let (second, _second) = kio::clock::timeout(WAIT, dials.recv()).await.unwrap().unwrap();
	assert_eq!(second, url("second"));
	kio::clock::timeout(WAIT, async {
		let monitor = connection.monitor();
		let mut watch = monitor.watch();
		let mut state = watch.current();
		while state.connects != 2 {
			state = watch.changed().await.unwrap();
		}
	})
	.await
	.unwrap();
}

use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;

use klaw::{Disabled, Fair, Fairness, Machine, Property};
use moq_net::reconnect::{
	TargetSwitch,
	model::{Event, Model, Race, TargetList, Write},
};

#[derive(PartialEq, Eq)]
struct Connection {
	policy: Model,
	state: State<usize, (), usize>,
}

impl Clone for Connection {
	fn clone(&self) -> Self {
		Self {
			policy: self.policy.clone(),
			state: self.state.clone(),
		}
	}

	/// In place, as a search copies a state for each step it takes from it.
	fn clone_from(&mut self, source: &Self) {
		let Self { policy, state } = source;
		self.policy.clone_from(policy);
		self.state.clone_from(state);
	}
}

/// A search hashes every state it generates, one small field at a time, and klaw's hasher is
/// compiled unoptimized into this crate (kixel-ai/klaw#83). So collect the fields and digest them
/// once, in a dependency that is optimized.
impl Hash for Connection {
	fn hash<H: Hasher>(&self, state: &mut H) {
		let Self { policy, state: driver } = self;
		let mut fields = Fields::default();
		policy.hash(&mut fields);
		driver.hash(&mut fields);
		state.write(fields.digest().as_ref());
	}
}

/// What a value hashes, in order: each integer as a byte, or as [`Fields::WIDE`] and a word when
/// it does not fit one. No two sequences of integers collect alike.
struct Fields {
	bytes: [u8; Self::MAX],
	len: usize,
	words: [[u8; 8]; Self::MAX_WIDE],
	wide: usize,
}

impl Default for Fields {
	fn default() -> Self {
		Self {
			bytes: [0; Self::MAX],
			len: 0,
			words: [[0; 8]; Self::MAX_WIDE],
			wide: 0,
		}
	}
}

impl Fields {
	// Past any state here; one that outgrows them panics.
	const MAX: usize = 256;
	const MAX_WIDE: usize = 32;
	const WIDE: u8 = u8::MAX;

	fn digest(&self) -> rind::digest::Digest {
		let mut digest = rind::digest::Context::new(&rind::digest::SHA256);
		digest.update(&self.bytes[..self.len]);
		// The bytes say how many words follow, so only one split of the two fits any length.
		digest.update(self.words[..self.wide].as_flattened());
		digest.finish()
	}
}

impl Hasher for Fields {
	fn write(&mut self, bytes: &[u8]) {
		for &byte in bytes {
			self.write_u8(byte);
		}
	}

	fn write_u8(&mut self, value: u8) {
		self.write_u64(value.into());
	}

	fn write_u16(&mut self, value: u16) {
		self.write_u64(value.into());
	}

	fn write_u32(&mut self, value: u32) {
		self.write_u64(value.into());
	}

	fn write_u64(&mut self, value: u64) {
		self.bytes[self.len] = if value < Self::WIDE as u64 {
			value as u8
		} else {
			self.words[self.wide] = value.to_le_bytes();
			self.wide += 1;
			Self::WIDE
		};
		self.len += 1;
	}

	fn write_usize(&mut self, value: usize) {
		self.write_u64(value as u64);
	}

	fn finish(&self) -> u64 {
		unreachable!("only collects")
	}
}

impl std::fmt::Debug for Connection {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Connection")
			.field("live", &self.state.lifecycle.live().map(|live| live.session))
			.field("predecessor", &self.policy.predecessor())
			.field("starts", &self.state.connects)
			.field("ends", &self.state.ended)
			.finish()
	}
}

fn address(id: usize) -> SocketAddr {
	SocketAddr::from(([127, 0, 0, 1], u16::try_from(id).unwrap() + 1))
}

impl Connection {
	/// Take `event`, returning what it writes. [`Connection::walk`] reads it typed.
	fn take(&mut self, event: Event) -> Option<Write> {
		let write = self.policy.step(event);
		if let Some(write) = write {
			match write {
				Write::Established(id) => self.state.connected(
					id,
					id,
					Some(address(id)),
					self.policy.deadline(),
					kio::clock::Instant::ZERO,
				),
				Write::Migrating(id, deadline) => {
					self.state.migrating(&id, deadline, Some(address(id)));
				}
				Write::Retired => {
					self.state.retired();
				}
				Write::Offline => self.state.offline(Some(())),
				Write::Retrying => self.state.retrying(()),
				Write::Done => {
					self.state.end(Some(()));
				}
			}
			// No transition consults the absolute revision, which grows on each failed retry,
			// or the drop count and time.
			self.state.lifecycle_revision = 0;
			self.state.disconnects = 0;
			self.state.last_disconnected = None;
			let pairs = self.state.connects.min(self.state.ended);
			self.state.connects -= pairs;
			self.state.ended -= pairs;
		}
		write
	}
}

impl Machine for Connection {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if let Some(write) = cx.mutate().take(event) {
			cx.emit(|| write);
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let lifecycle = &self.state.lifecycle;
		let serving = lifecycle.live();
		if self.state.connects != self.state.ended + u64::from(serving.is_some()) {
			return Err("PresenceBalanced");
		}
		if serving.is_some_and(|live| live.info != live.session) {
			return Err("RestoredIdentity");
		}
		if serving.is_some_and(|live| live.observed_address != Some(address(live.session))) {
			return Err("ServingAddress");
		}
		// Our handover never ends the only session serving.
		if serving.is_some_and(|live| self.policy.expiring() == Some(live.session)) {
			return Err("ServingDeadline");
		}
		self.policy.check(
			serving.map(|live| (live.session, live.migrating.is_some())),
			lifecycle.predecessor().map(|p| p.session),
			matches!(lifecycle, Lifecycle::Offline { .. }),
			lifecycle.is_closed(),
		)
	}

	fn events(&self, out: &mut Vec<Event>) {
		self.policy.events(out);
	}
	fn quiet(&self) -> Result<(), &'static str> {
		if self.policy.done() { Ok(()) } else { Err("Deadlock") }
	}
}

impl Fair for Connection {
	type Class = Event;
	fn fairness(&self, event: &Event, _: &Self, out: &mut Vec<Fairness<Event>>) {
		match event {
			Event::Poll | Event::Retire => out.push(Fairness::Weak(*event)),
			Event::Close(id) if self.policy.waiting_for_close() == Some(*id) => out.push(Fairness::Weak(*event)),
			_ => {}
		}
	}
}

fn check(restart: Restart, dials: bool) {
	let init = Connection {
		policy: Model::new(restart, dials),
		state: State::default(),
	};
	witnesses(init.clone(), restart, dials);
	check_handover(init, restart);
}

/// A search of the million states a handover takes, by fingerprint: keeping each to match it
/// exactly takes 1.1 GB rather than 130 MB, and a third more CPU.
fn searching<'a>(init: Connection) -> klaw::Checker<'a, Connection> {
	klaw::checker(init).fingerprint()
}

fn check_handover(init: Connection, restart: Restart) {
	let mut properties = Vec::new();
	for id in 0..2 {
		properties.push(Property::leads_to(
			"HandoverCompletes",
			// One serves on until a successor is established, and again if that successor closes,
			// so only a running cap promises an end.
			move |m: &Connection| m.policy.expiring() == Some(id),
			move |m| m.policy.expiring() != Some(id),
		));
		if restart == Restart::Handoff {
			properties.push(Property::leads_to(
				"RestartCompletes",
				move |m: &Connection| m.policy.waiting_for_close() == Some(id),
				move |m| m.policy.waiting_for_close() != Some(id),
			));
		}
	}
	let stats = searching(init).live(&properties).unwrap().stats;
	eprintln!("{stats:?}");
}

#[test]
fn redial() {
	check(Restart::Redial, false);
}

#[test]
fn handoff() {
	check(Restart::Handoff, false);
}

#[test]
fn direct() {
	use Event::*;
	let init = Connection {
		policy: Model::direct(),
		state: State::default(),
	};
	let mut peer = init.clone();
	assert_eq!(peer.walk(&[Poll, Failed, Backoff, Poll]), [Write::Retrying]);
	assert_eq!(
		peer.walk(&[
			Connected {
				silent: false,
				fallback: true
			},
			Goaway(0, moq_net::reconnect::model::REFUSED),
			Poll,
			Poll,
		]),
		[Write::Established(0)]
	);
	assert_eq!(peer.policy.waiting_for_close(), Some(0));
	check_handover(init, Restart::Handoff);
}

#[test]
fn dials() {
	check(Restart::Redial, true);
}

/// The caller replaces its targets twice, at any point between two polls.
fn check_updates(restart: Restart, dials: bool, switch: TargetSwitch, race: Race) {
	let init = Connection {
		policy: Model::new(restart, dials).with_target_updates(switch, 2, race),
		state: State::default(),
	};
	update_witnesses(init.clone(), dials, switch, race);
	let stats = searching(init)
		// Not `live`, which takes twice the processor time and memory on several threads.
		// `.config/nextest.toml` reserves as many threads.
		.threads(NonZeroUsize::new(4).unwrap())
		.check()
		.unwrap()
		.stats;
	eprintln!("{stats:?}");
}

#[test]
fn target_updates_keep() {
	check_updates(Restart::Handoff, false, TargetSwitch::Keep, Race::Handover);
}

#[test]
fn target_updates_keep_probing() {
	check_updates(Restart::Redial, true, TargetSwitch::Keep, Race::Probe);
}

#[test]
fn target_updates_failback() {
	check_updates(Restart::Redial, true, TargetSwitch::Failback, Race::Handover);
}

#[test]
fn target_updates_failback_probing() {
	check_updates(Restart::Handoff, false, TargetSwitch::Failback, Race::Probe);
}

// Keep non-vacuity checks on the same events the search can actually take.
// Branching from a prefix also exercises races on either side of a publication.
impl Connection {
	fn walk(&mut self, events: &[Event]) -> Vec<Write> {
		let mut writes = Vec::new();
		for &event in events {
			let mut enabled = Vec::new();
			self.events(&mut enabled);
			assert!(
				enabled.contains(&event),
				"{event:?} unavailable in {self:?}: {enabled:?}"
			);
			writes.extend(self.take(event));
			self.invariant().unwrap();
		}
		writes
	}

	fn dial(&mut self, dials: bool) {
		self.walk(&[Event::Poll]);
		if dials {
			self.walk(&[Event::Sign(true), Event::Poll]);
		}
	}
}

fn witnesses(mut start: Connection, restart: Restart, dials: bool) {
	use Event::*;
	use moq_net::reconnect::model::{B, REFUSED};
	const CONNECT: Event = Connected {
		silent: false,
		fallback: false,
	};

	if dials {
		assert_eq!(start.clone().walk(&[Poll, Sign(false), Poll]), [Write::Done]);
	}
	start.dial(dials);
	assert_eq!(start.clone().walk(&[Failed]), [Write::Done]);
	assert_eq!(start.clone().walk(&[Timeout, Poll, Poll]), [Write::Done]);
	for (refusal, write) in [
		(&[FailedBusy][..], Write::Retrying),
		(&[CONNECT, CloseBusy(0), Poll], Write::Offline),
	] {
		let mut busy = start.clone();
		assert_eq!(busy.walk(refusal), [write]);
		busy.walk(&[Poll, Backoff]);
		busy.dial(dials);
		assert_eq!(busy.clone().walk(&[Failed]), [Write::Done]);
		assert_eq!(busy.walk(&[CONNECT, Accept, Poll]), [Write::Established(0)]);
	}
	assert_eq!(start.clone().walk(&[CONNECT, Healthy, Close(0), Poll]), [Write::Done]);
	assert_eq!(
		start.clone().walk(&[CONNECT, Goaway(0, REFUSED), Poll, Poll]),
		[Write::Established(0), Write::Done]
	);
	assert_eq!(
		start.clone().walk(&[
			Connected {
				silent: true,
				fallback: false
			},
			Healthy,
			Poll
		]),
		[Write::Established(0)]
	);

	// A young draining peer can close in the same wake, or after we start
	// waiting for it. Reach both the trigger and outcome for each slot.
	let mut second = start.clone();
	assert_eq!(second.walk(&[CONNECT, Accept, Poll]), [Write::Established(0)]);
	assert!(matches!(
		second.walk(&[Healthy, Goaway(0, B), Poll])[..],
		[Write::Migrating(0, _)]
	));
	assert_eq!(second.policy.predecessor(), Some(0));
	second.dial(dials);
	if restart == Restart::Handoff {
		for (id, mut m) in [start.clone(), second.clone()].into_iter().enumerate() {
			m.walk(&[CONNECT, Goaway(id, "")]);
			assert_eq!(m.clone().walk(&[Close(id), Poll]), [Write::Established(id)]);
			assert_eq!(m.walk(&[Poll, Poll]), [Write::Established(id)]);
			assert_eq!(m.policy.waiting_for_close(), Some(id));
			m.walk(&[Close(id), Poll]);
			assert_eq!(m.policy.waiting_for_close(), None);
		}
	}

	// Without a successor only its peer ends it. A completion can arrive after Retired but
	// before its queued Offline.
	assert_eq!(second.policy.expiring(), None);
	let mut expired = second.clone();
	assert_eq!(expired.walk(&[Close(0), Poll]), [Write::Retired]);
	assert!(matches!(expired.state.lifecycle, Lifecycle::Offline { .. }));
	assert_eq!(expired.walk(&[CONNECT, Poll, Accept, Poll]), [Write::Established(0)]);

	assert_eq!(second.walk(&[CONNECT, Accept, Poll]), [Write::Established(1)]);
	// Its handover ends it while the successor serves, and no longer once that closed.
	assert_eq!(second.policy.expiring(), Some(0));
	assert_eq!(second.clone().walk(&[Retire, Poll]), [Write::Retired]);
	let mut returned = second.clone();
	assert!(matches!(
		returned.walk(&[Retire, Close(1), Poll, Poll])[..],
		[Write::Migrating(0, _), Write::Retrying]
	));
	assert_eq!(returned.policy.expiring(), None);
	assert_eq!(returned.state.lifecycle.live().unwrap().info, 0);
	// An idle predecessor closes only once its successor has synced, so a successor lost
	// before then hands serving back.
	assert!(matches!(
		second.clone().walk(&[Idle, Poll, Close(1), Poll, Poll])[..],
		[Write::Migrating(0, _), Write::Retrying]
	));
	assert_eq!(
		second
			.clone()
			.walk(&[Idle, Synced, Poll, Close(1), Poll, Close(0), Poll]),
		[Write::Offline, Write::Retired]
	);
	assert!(matches!(
		second.walk(&[Healthy, Goaway(1, ""), Poll])[..],
		[Write::Migrating(1, _)]
	));
	assert_eq!(second.policy.predecessor(), Some(1));
	assert_eq!(second.walk(&[Close(1), Poll]), [Write::Retired]);
	assert_eq!(second.policy.predecessor(), None);

	// A handover asked for keeps the session serving, uncapped, until its successor does, and
	// again once that successor closes.
	let mut asked = start.clone();
	asked.walk(&[CONNECT, Accept, Poll]);
	assert!(matches!(
		asked.walk(&[Healthy, Handover, Poll])[..],
		[Write::Migrating(0, _)]
	));
	assert_eq!((asked.policy.predecessor(), asked.policy.expiring()), (Some(0), None));
	asked.dial(dials);
	assert_eq!(asked.walk(&[CONNECT, Accept, Poll]), [Write::Established(1)]);
	assert_eq!(asked.policy.expiring(), Some(0));
	assert!(matches!(
		asked.walk(&[Close(1), Poll, Poll])[..],
		[Write::Migrating(0, _), Write::Retrying]
	));
	assert_eq!((asked.policy.predecessor(), asked.policy.expiring()), (Some(0), None));

	// A successful fallback probe starts the handshake. A late redirect
	// overrides its destination and requires fresh credentials.
	start.walk(&[
		Connected {
			silent: false,
			fallback: true,
		},
		Accept,
		Poll,
		ProbeDue,
	]);
	start.dial(dials);
	assert!(start.clone().walk(&[Probed(false)]).is_empty());
	assert!(matches!(
		start.clone().walk(&[CloseBeforeWatcher(0), Probed(true), Poll])[..],
		[Write::Migrating(0, _), Write::Retired]
	));
	assert!(matches!(start.walk(&[Probed(true)])[..], [Write::Migrating(0, _)]));
	// A redirect arriving while the new session serves is still owed if
	// that session fails and the fallback takes over again.
	let mut handback = start.clone();
	handback.walk(&[CONNECT, Accept, Poll, Goaway(0, B), Close(1), Poll, Poll, Backoff]);
	handback.dial(dials);
	assert_eq!(handback.walk(&[CONNECT, Accept, Poll]), [Write::Established(1)]);

	start.walk(&[Goaway(0, B), Poll]);
	start.dial(dials);
	assert_eq!(start.walk(&[Failed]), [Write::Retrying]);
}

/// Each way an update moves a session, or doesn't, is one the search reaches.
fn update_witnesses(mut start: Connection, dials: bool, switch: TargetSwitch, race: Race) {
	use Event::*;
	use moq_net::reconnect::model::B;
	let connect = Connected {
		silent: false,
		fallback: race == Race::Probe,
	};
	let migrates = |writes: &[Write], id| matches!(writes, [Write::Migrating(old, _)] if *old == id);

	// A dial in flight for the old list is dropped, one yet to be signed unseen.
	if dials {
		start
			.clone()
			.walk(&[Poll, SetTargets(TargetList::B), Poll, Sign(true), Poll, connect]);
	}
	start.dial(dials);
	let mut dialing = start.clone();
	dialing.walk(&[SetTargets(TargetList::BA), Poll]);
	dialing.dial(dials);
	dialing.walk(&[Failed]);
	if dials {
		dialing.walk(&[Sign(true), Poll]);
	}
	assert_eq!(dialing.walk(&[connect, Accept, Poll]), [Write::Established(0)]);

	// A session yet to be established is replaced without a handover.
	let mut pending = start.clone();
	pending.walk(&[connect, SetTargets(TargetList::B)]);
	pending.dial(dials);
	assert_eq!(pending.walk(&[connect, Accept, Poll]), [Write::Established(0)]);

	start.walk(&[connect, Accept, Poll, Healthy]);
	// Adding a fallback moves nothing, removing the target does, and a preferred one only under
	// `Failback`.
	assert!(start.clone().walk(&[SetTargets(TargetList::AB), Poll]).is_empty());
	assert!(migrates(&start.clone().walk(&[SetTargets(TargetList::B), Poll]), 0));
	let preferred = start.clone().walk(&[SetTargets(TargetList::BA), Poll]);
	match switch {
		TargetSwitch::Failback => assert!(migrates(&preferred, 0)),
		_ => assert!(preferred.is_empty()),
	}
	// A session its peer redirected here stays, even behind the address that sent it.
	let mut redirected = start.clone();
	assert!(migrates(&redirected.walk(&[Goaway(0, B), Poll]), 0));
	redirected.dial(dials);
	redirected.walk(&[connect, Accept, Poll, Close(0), Poll]);
	assert!(redirected.walk(&[SetTargets(TargetList::AB), Poll]).is_empty());
	if race == Race::Probe {
		// A probe in flight outlives an update that keeps its session, and no other.
		start.walk(&[ProbeDue]);
		start.dial(dials);
		let mut kept = start.clone();
		kept.walk(&[SetTargets(TargetList::AB)]);
		assert!(migrates(&kept.walk(&[Probed(true)]), 0));
		assert!(migrates(&start.walk(&[SetTargets(TargetList::B), Poll, Poll]), 0));
	}
}

/// Complete a WebSocket dial in the poll between Retired and Offline(None).
/// The latter belongs to the old session, so the next race must still
/// remember that WebSocket won for the new one.
#[tokio::test(start_paused = true)]
async fn retirement_keeps_a_new_fallback() {
	let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
	let mut client = tests::fallback_client(crate::origin::spawn(), std::sync::Arc::new(true.into()), accepted);
	let dial = client.dialer.take().unwrap();
	let state = std::sync::Arc::new(std::sync::Mutex::new(None::<Monitor>));
	let second = state.clone();
	client.dialer = Some(std::sync::Arc::new(move |addr, moq, record| {
		let dialed = dial(addr, moq, record);
		let monitor = second.lock().unwrap().take();
		Box::pin(async move {
			let result = dialed.await?;
			if let Some(monitor) = monitor {
				let mut watch = monitor.watch();
				let mut seen = watch.current();
				while !matches!(seen.phase, Phase::Disconnected { .. }) {
					seen = watch.changed().await?;
				}
			}
			Ok(result)
		})
	}));
	let url: url::Url = "https://between-retired-and-offline.test/".parse().unwrap();
	let connection = client.connect(url.clone()).await.unwrap();
	*state.lock().unwrap() = Some(connection.monitor());
	let (_, draining) = sessions.recv().await.unwrap();
	draining.goaway(moq_net::goaway::Goaway::new()).unwrap();
	let (_, _second) = sessions.recv().await.unwrap();
	let monitor = connection.monitor();
	let mut watch = monitor.watch();
	let mut seen = watch.current();
	while seen.connects == 1 {
		seen = watch.changed().await.unwrap();
	}
	assert!(crate::websocket::won(&url));
}

/// Tokens set before the loop applies an accepted address update refuse it there: the session and
/// its addresses stay, a redial queued with it still happens, and setting it again is refused.
#[tokio::test(start_paused = true)]
async fn an_update_refused_by_later_tokens_keeps_the_session() {
	const WAIT: Duration = Duration::from_secs(120);
	let first: url::Url = "https://first.test/".parse().unwrap();
	let jwt: url::Url = "https://second.test/?jwt=caller".parse().unwrap();
	let (client, mut dials) = dialable();
	let connection = kio::clock::timeout(WAIT, client.connect(first.clone()))
		.await
		.unwrap()
		.unwrap();
	let (dialed, _first) = dials.recv().await.unwrap();
	assert_eq!(dialed, first);

	// Nothing awaits between these, so the loop sees them together.
	connection.set_addrs(jwt.clone()).unwrap();
	connection.tokens().set(vec!["configured".parse().unwrap()]);
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert!(connection.live().is_some(), "the refused update ended the session");
	assert!(dials.try_recv().is_err(), "the refused update moved the session");
	assert!(matches!(
		connection.set_addrs(jwt.clone()),
		Err(Error::UrlJwtWithTokens)
	));

	connection.tokens().set(Vec::new());
	connection.set_addrs(jwt.clone()).unwrap();
	connection.tokens().set(vec!["configured".parse().unwrap()]);
	connection.redial();
	let (dialed, _again) = kio::clock::timeout(WAIT, dials.recv()).await.unwrap().unwrap();
	assert_eq!(dialed, first, "the redial kept the applied address");

	connection.tokens().set(Vec::new());
	connection.set_addrs(jwt.clone()).unwrap();
	let (dialed, _second) = kio::clock::timeout(WAIT, dials.recv()).await.unwrap().unwrap();
	assert_eq!(dialed, jwt);
}
