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
	let (session, _server) = futures::join!(
		async {
			let (session, driver) = dial.connect(now, client).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(now, server).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		}
	);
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
	);
	shared.migrating(&session, now, Estimates::default());
	assert!(matches!(monitor.state().phase, Phase::Migrating { .. }));
	session.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
	shared.retired();
	assert!(matches!(monitor.state().phase, Phase::Disconnected { .. }));
	assert!(monitor.snapshot().is_none());
	assert_eq!(monitor.presence().sessions_ended, 1);
}

use klaw::{Disabled, Explore, Fair, Machine, Property};
use moq_net::reconnect::model::{Event, Model, Write};

#[derive(Clone, PartialEq, Eq, Hash)]
struct Connection {
	policy: Model,
	state: State<usize, (), usize>,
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

impl Machine for Connection {
	type Event = Event;
	type Output = Write;

	fn step(&mut self, event: Event, out: &mut Vec<Write>) -> Result<(), Disabled> {
		if let Some(write) = self.policy.step(event) {
			out.push(write);
			match write {
				Write::Established(id) => self
					.state
					.connected(id, id, Some(address(id)), kio::clock::Instant::ZERO),
				Write::Migrating(id, deadline) => {
					self.state
						.migrating(&id, deadline, Estimates::default(), Some(address(id)));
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
		self.policy.check(
			serving.map(|live| (live.session, live.migrating.is_some())),
			lifecycle.predecessor().map(|p| p.session),
			matches!(lifecycle, Lifecycle::Offline { .. }),
			lifecycle.is_closed(),
		)
	}
}

impl Explore for Connection {
	fn events(&self, out: &mut Vec<Event>) {
		self.policy.events(out);
	}
	fn quiet(&self) -> Result<(), &'static str> {
		if self.policy.done() { Ok(()) } else { Err("Deadlock") }
	}
}

impl Fair for Connection {
	type Class = Event;
	fn fairness(&self, event: &Event) -> Option<Event> {
		match event {
			Event::Poll | Event::Retire => Some(*event),
			Event::Close(id) if self.policy.waiting_for_close() == Some(*id) => Some(*event),
			_ => None,
		}
	}
	fn strong(_: &Event) -> bool {
		false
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

fn check_handover(init: Connection, restart: Restart) {
	let mut properties = Vec::new();
	for id in 0..2 {
		properties.push(Property::leads_to(
			"HandoverCompletes",
			move |m: &Connection| m.policy.predecessor() == Some(id),
			move |m| m.policy.predecessor() != Some(id),
		));
		if restart == Restart::Handoff {
			properties.push(Property::leads_to(
				"RestartCompletes",
				move |m: &Connection| m.policy.waiting_for_close() == Some(id),
				move |m| m.policy.waiting_for_close() != Some(id),
			));
		}
	}
	let stats = klaw::checker(init).live(&properties).unwrap();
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
			self.step(event, &mut writes).unwrap();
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

	// A completion can arrive after Retired but before its queued Offline.
	let mut expired = second.clone();
	assert_eq!(expired.walk(&[Retire, Poll]), [Write::Retired]);
	assert!(matches!(expired.state.lifecycle, Lifecycle::Offline { .. }));
	assert_eq!(expired.walk(&[CONNECT, Poll, Accept, Poll]), [Write::Established(0)]);

	assert_eq!(second.walk(&[CONNECT, Accept, Poll]), [Write::Established(1)]);
	let mut returned = second.clone();
	assert!(matches!(
		returned.walk(&[Close(1), Poll, Poll])[..],
		[Write::Migrating(0, _), Write::Retrying]
	));
	assert_eq!(returned.state.lifecycle.live().unwrap().info, 0);
	let mut drained = second.clone();
	assert_eq!(
		drained.walk(&[Idle, Poll, Close(1), Poll, Close(0), Poll]),
		[Write::Offline, Write::Retired]
	);
	assert!(matches!(
		second.walk(&[Healthy, Goaway(1, ""), Poll])[..],
		[Write::Migrating(1, _)]
	));
	assert_eq!(second.policy.predecessor(), Some(1));
	assert_eq!(second.walk(&[Retire, Poll]), [Write::Retired]);
	assert_eq!(second.policy.predecessor(), None);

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
				let mut seen = monitor.state();
				while !matches!(seen.phase, Phase::Disconnected { .. }) {
					seen = monitor.state_changed(seen.revision).await?;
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
	let mut seen = monitor.state();
	while connection.connects() == 1 {
		seen = monitor.state_changed(seen.revision).await.unwrap();
	}
	assert!(crate::websocket::won(&url));
}
