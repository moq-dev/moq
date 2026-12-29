//! The policy driven over in-memory sessions on the simulated clock, so each timing is exact.
//!
//! [`model`] and `moq-tokio`'s connection model explore the order of dials, sessions, GOAWAYs and
//! probes at one address. These check what they leave out: durations, jitter, walks over several
//! addresses, redirect loops, credentials, the errors reported, and the real [`Session`] under it all.

use super::*;
use crate::frame::Frame;
use crate::model::ProduceTest;
use crate::transport::memory;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

const INITIAL: Duration = Duration::from_millis(100);
const MAX: Duration = Duration::from_millis(400);

#[derive(Clone, Debug, thiserror::Error)]
enum TestError {
	#[error(transparent)]
	Net(#[from] Error),
	#[error(transparent)]
	Policy(#[from] Failure),
	#[error("dial failed")]
	Dial,
	#[error("gave up")]
	GaveUp,
}

type Machine = Reconnect<Url, TestError>;

fn url(value: &str) -> Url {
	value.parse().expect("valid url")
}

fn config(initial: Duration, timeout: Option<Duration>) -> Config {
	let mut config = Config::default();
	config.backoff_mut().initial = initial;
	config.backoff_mut().max = Some(MAX);
	config.backoff_mut().timeout = timeout;
	config
}

/// A policy over `targets`, from now.
fn policy(config: Config, targets: &[&str]) -> Machine {
	policy_tokens(config, targets, auth::Tokens::new(Vec::new()))
}

fn policy_tokens(config: Config, targets: &[&str], tokens: auth::Tokens) -> Machine {
	Reconnect::new(
		config,
		targets.iter().map(|target| url(target)).collect(),
		tokens,
		kio::clock::now(),
	)
	.unwrap()
}

/// `machine` as it stands once a session has been established, so a failed walk retries.
fn established(mut machine: Machine) -> Machine {
	machine.core.established = true;
	machine
}

/// How two in-memory sessions meet.
struct Link {
	version: crate::Version,
	latency: Duration,
	/// Leave the client's tokens unanswered.
	withhold: bool,
}

impl Default for Link {
	fn default() -> Self {
		Self {
			version: "moq-lite-07".parse().unwrap(),
			latency: Duration::ZERO,
			withhold: false,
		}
	}
}

/// Connect `dial` to `serve`, returning the client and server sessions, and with `withhold` the
/// queue that keeps the client's tokens unanswered while it is held.
async fn pair(dial: crate::Client, serve: crate::Server, link: Link) -> (Session, Session, Option<auth::Requests>) {
	let (client, server) = memory::pair({
		let mut config = memory::Config::default();
		config.protocol = Some(link.version.alpn().to_string());
		config.latency = link.latency;
		config
	});
	let dial = dial.with_versions(link.version.into());
	let serve = serve.with_versions(link.version.into());
	let (client, (server, requests)) = futures_util::future::join(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let mut handshake = serve.handshake(kio::clock::now(), server).await.unwrap();
			let requests = link.withhold.then(|| handshake.requests());
			let (session, driver) = handshake.ok().await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			(session, requests)
		},
	)
	.await;
	(client, server, requests)
}

/// The next action that is not a wait, sleeping on the simulated clock meanwhile.
async fn next<A: Clone, E: Clone + std::fmt::Display + From<Error> + From<Failure>>(
	machine: &mut Reconnect<A, E>,
) -> Action<A, E> {
	let mut sleep: Option<kio::clock::Sleep> = None;
	kio::wait(|waiter| {
		loop {
			match machine.poll(kio::clock::now(), waiter) {
				Action::Wait(Some(at)) => {
					let timer = sleep.get_or_insert_with(|| kio::clock::sleep_until(at));
					if timer.deadline() != at {
						timer.reset(at);
					}
					if waiter.poll_future(std::pin::Pin::new(timer)).is_pending() {
						return Poll::Pending;
					}
				}
				Action::Wait(None) => return Poll::Pending,
				action => return Poll::Ready(action),
			}
		}
	})
	.await
}

fn name<A, E>(action: &Action<A, E>) -> &'static str {
	match action {
		Action::Dial(_) => "dial",
		Action::Established(_) => "established",
		Action::Abandon => "abandon",
		Action::Migrating => "migrating",
		Action::Retired => "retired",
		Action::Offline(_) => "offline",
		Action::Retrying(_) => "retrying",
		Action::Wait(_) => "wait",
		Action::Probe(_) => "probe",
		Action::Done(_) => "done",
	}
}

/// Check the policy's next actions by name, returning the last.
async fn expect<A: Clone>(machine: &mut Reconnect<A, TestError>, names: &[&str]) -> Action<A, TestError> {
	let mut last = None;
	for (index, expected) in names.iter().enumerate() {
		let action = next(machine).await;
		assert_eq!(name(&action), *expected, "action {index} of {names:?}");
		last = Some(action);
	}
	last.expect("names an action")
}

/// The attempt of the policy's next action, which must be a dial.
async fn dial<A: Clone>(machine: &mut Reconnect<A, TestError>) -> Attempt<A> {
	match expect(machine, &["dial"]).await {
		Action::Dial(attempt) => attempt,
		_ => unreachable!("named above"),
	}
}

/// The next action, which must be a probe; returns when it was asked for.
async fn probe(machine: &mut Machine) -> Instant {
	expect(machine, &["probe"]).await;
	kio::clock::now()
}

/// A policy over one address whose sessions the test connects itself, holding both ends of each.
struct Rig {
	machine: Machine,
	clients: Vec<Session>,
	servers: Vec<Session>,
	held: Vec<Box<dyn std::any::Any>>,
}

impl Rig {
	fn new(config: Config) -> Self {
		Self::over(policy(config, &["https://peer:1/"]))
	}

	fn over(machine: Machine) -> Self {
		Self {
			machine,
			clients: Vec::new(),
			servers: Vec::new(),
			held: Vec::new(),
		}
	}

	/// One whose first session is established and past the healthy bar. A busy one carries a
	/// subscription until the rig drops.
	async fn healthy(config: Config, busy: bool) -> Self {
		Self::healthy_over(config, busy, Link::default()).await
	}

	/// [`Self::healthy`], its first session over a wire whose GOAWAY carries a deadline.
	async fn healthy_deadline(config: Config, busy: bool) -> Self {
		let link = Link {
			version: "moq-transport-22".parse().unwrap(),
			..Default::default()
		};
		Self::healthy_over(config, busy, link).await
	}

	async fn healthy_over(config: Config, busy: bool, link: Link) -> Self {
		let mut rig = Self::new(config);
		rig.expect(&["dial"]).await;
		match busy {
			true => rig.connect_busy(link).await,
			false => {
				rig.connect_over(link).await;
			}
		}
		rig.expect(&["established"]).await;
		kio::clock::sleep(config.healthy * 2).await;
		rig
	}

	/// One whose first session is live on a fallback, ready to probe.
	async fn fallback(config: Config) -> Self {
		let mut rig = Self::new(config);
		rig.expect(&["dial"]).await;
		rig.connect().await;
		rig.machine.fallback(kio::clock::now());
		rig.expect(&["established"]).await;
		rig
	}

	async fn expect(&mut self, names: &[&str]) -> Action<Url, TestError> {
		expect(&mut self.machine, names).await
	}

	/// Report the dial in flight as `ends`.
	fn connected(&mut self, client: Session, server: Session) {
		self.machine.connected(kio::clock::now(), client.clone());
		self.clients.push(client);
		self.servers.push(server);
	}

	/// Connect the dial in flight to a peer that serves nothing.
	async fn connect(&mut self) {
		self.connect_over(Link::default()).await;
	}

	async fn connect_over(&mut self, link: Link) -> Option<auth::Requests> {
		let (client, server, requests) = pair(crate::Client::new(), crate::Server::new(), link).await;
		self.connected(client, server);
		requests
	}

	/// Connect the dial in flight to a peer whose broadcast the client subscribes to.
	async fn connect_busy(&mut self, link: Link) {
		let (publisher, route, track) = feed();
		let subscriber = origin(2);
		let dial = crate::Client::new().with_subscriber(subscriber.clone());
		let serve = crate::Server::new().with_publisher(publisher.consume());
		let (client, server, _) = pair(dial, serve, link).await;
		let mut sub = subscribe(&subscriber).await;
		let group = track
			.append_group(Frame::new(crate::Timestamp::ZERO, b"live".as_ref()))
			.unwrap();
		group.finish().unwrap();
		sub.recv_group().await.unwrap().expect("the track ended");
		self.held = vec![Box::new(sub), Box::new(track), Box::new(route), Box::new(publisher)];
		self.connected(client, server);
	}

	/// Have the latest session's peer send a GOAWAY naming `uri`, empty for a restart.
	fn goaway(&self, uri: &str) {
		let goaway = match uri {
			"" => goaway::Goaway::new(),
			uri => goaway::Goaway::redirect(uri),
		};
		self.servers.last().expect("a session").goaway(goaway).unwrap();
	}

	/// Have the latest session's peer send a GOAWAY closing it after `timeout`.
	fn drain(&self, timeout: Duration) {
		let goaway = goaway::Goaway::new().with_timeout(Some(timeout));
		self.servers.last().expect("a session").goaway(goaway).unwrap();
	}

	/// Close the latest session from its peer's side, once the client sees it.
	async fn close(&mut self) {
		drop(self.servers.pop());
		self.clients.last().expect("a session").closed().await;
	}

	/// Check the policy only waits for now, returning until when.
	fn waits(&mut self) -> Option<Instant> {
		match self.machine.poll(kio::clock::now(), &kio::Waiter::noop()) {
			Action::Wait(at) => at,
			action => panic!("expected the policy to wait, got {action:?}"),
		}
	}

	/// Check the policy asks for nothing more in the next minute.
	async fn rests(&mut self) {
		if let Ok(action) = kio::clock::timeout(Duration::from_secs(60), next(&mut self.machine)).await {
			panic!("expected the policy to rest, got {action:?}");
		}
	}
}

fn is_closed(session: &Session) -> bool {
	session.poll_closed(&kio::Waiter::noop()).is_ready()
}

fn origin(id: u64) -> crate::origin::Producer {
	crate::origin::Config::new(std::num::NonZeroU64::new(id).unwrap()).produce()
}

/// An origin announcing a live millisecond track at `bcast/video`, with nothing written yet.
fn feed() -> (crate::origin::Producer, crate::origin::Route, crate::track::Producer) {
	let publisher = origin(1);
	let route = publisher.route("bcast", crate::origin::RouteOptions::hidden()).unwrap();
	let info = crate::track::Info::default().with_timescale(crate::Timescale::MILLI);
	let track = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();
	(publisher, route, track)
}

/// Subscribe to [`feed`]'s track through `subscriber`.
async fn subscribe(subscriber: &crate::origin::Producer) -> crate::track::Subscriber {
	let mut remote = subscriber.consume().follow("bcast", None).unwrap();
	let remote = remote.available().await.expect("the broadcast resolves").unwrap();
	remote.track("video").unwrap().subscribe(None).await.unwrap()
}

/// What the peer at an address does with each dial.
#[derive(Clone)]
enum Peer {
	/// Accept, then drop the session at once.
	Close,
	/// Accept, then send a GOAWAY naming this URI (empty for a restart) and keep serving.
	Goaway(&'static str),
	/// Accept and keep serving.
	Serve,
	/// Accept and keep serving, but never answer the connection credential.
	Withhold,
	/// Accept, then close the session with this code before answering the connection credential.
	Refuse(crate::SessionError),
	/// Fail the dial, judged as this.
	Fail(Verdict),
	/// Never answer.
	Hang,
}

/// A record of one policy run.
#[derive(Default)]
struct Run {
	/// The URL and instant of each session that came up.
	accepts: Vec<(Url, Instant)>,
	/// The URL of every dial.
	dials: Vec<String>,
	/// The connection credential each dial carried.
	tokens: Vec<Option<String>>,
	/// Every action other than a dial, a wait, or the end, by name.
	events: Vec<&'static str>,
	/// The server sides still serving.
	servers: Vec<Session>,
	/// The auth queues of the servers withholding their answer.
	withheld: Vec<auth::Requests>,
}

impl Run {
	/// Refuse the first session, as a rejected credential.
	fn refuse(&mut self) {
		self.servers
			.remove(0)
			.abort(Error::Stream(crate::StreamError::Unauthorized));
	}

	/// Check each gap between consecutive sessions against the jittered delay it should
	/// have waited: between a quarter of `delay` and all of it, starting at `initial` and
	/// doubling up to `max`.
	fn assert_paced(&self, initial: Duration, max: Duration) {
		let mut delay = initial;
		for (index, pair) in self.accepts.windows(2).enumerate() {
			let gap = pair[1].1 - pair[0].1;
			assert!(
				gap >= delay / 4 && gap <= delay,
				"retry {index} waited {gap:?}, outside the jittered {delay:?}"
			);
			delay = (delay * 2).min(max);
		}
	}
}

/// Drive `machine` against `peers` until it ends, or until `stop` says so.
async fn drive<A: Target>(
	machine: &mut Reconnect<A, TestError>,
	peers: &[(&str, Peer)],
	run: &mut Run,
	mut stop: impl FnMut(&Run) -> bool,
) -> Option<Result<(), TestError>> {
	while !stop(run) {
		let attempt = match next(machine).await {
			Action::Dial(attempt) => attempt,
			Action::Done(res) => return Some(res),
			action => {
				run.events.push(name(&action));
				continue;
			}
		};
		let target = attempt.target().url().clone();
		run.dials.push(target.to_string());
		run.tokens.push(attempt.token.clone());
		let (_, peer) = peers
			.iter()
			.find(|(peer, _)| url(peer) == target)
			.expect("an unknown peer");
		match peer {
			Peer::Hang => {}
			Peer::Fail(verdict) => machine.failed(kio::clock::now(), TestError::Dial, *verdict),
			Peer::Close | Peer::Goaway(_) | Peer::Serve | Peer::Withhold | Peer::Refuse(_) => {
				let link = Link {
					withhold: matches!(peer, Peer::Withhold | Peer::Refuse(_)),
					..Default::default()
				};
				let (client, server, withheld) = pair(crate::Client::new(), crate::Server::new(), link).await;
				run.withheld.extend(withheld);
				run.accepts.push((target, kio::clock::now()));
				match peer {
					Peer::Close => drop(server),
					Peer::Refuse(code) => server.abort(code.clone().into()),
					Peer::Goaway(uri) => {
						let goaway = match *uri {
							"" => goaway::Goaway::new(),
							uri => goaway::Goaway::redirect(uri),
						};
						server.goaway(goaway).unwrap();
						run.servers.push(server);
					}
					_ => run.servers.push(server),
				}
				machine.connected(kio::clock::now(), client);
			}
		}
	}
	None
}

/// [`drive`] until the policy ends, returning how and the record.
async fn finish<A: Target>(
	machine: &mut Reconnect<A, TestError>,
	peers: &[(&str, Peer)],
) -> (Result<(), TestError>, Run) {
	let mut run = Run::default();
	let ended = drive(machine, peers, &mut run, |_| false).await;
	(ended.expect("only the end stops it"), run)
}

/// [`drive`] until `sessions` came up, returning the record.
async fn accept<A: Target>(machine: &mut Reconnect<A, TestError>, peers: &[(&str, Peer)], sessions: usize) -> Run {
	let mut run = Run::default();
	let ended = drive(machine, peers, &mut run, |run| run.accepts.len() == sessions).await;
	assert!(ended.is_none(), "the policy ended: {ended:?}");
	run
}

/// A peer that accepts and then closes every session at once never earns the healthy
/// reset: the delay escalates to the cap, and the timeout ends the policy.
#[kio::test]
async fn an_immediate_close_loop_escalates_until_the_timeout() {
	const TIMEOUT: Duration = Duration::from_secs(2);
	let started = kio::clock::now();
	let mut machine = established(policy(config(INITIAL, Some(TIMEOUT)), &["tcp://peer:1/"]));
	let (ended, run) = finish(&mut machine, &[("tcp://peer:1/", Peer::Close)]).await;
	assert!(
		matches!(ended, Err(TestError::Policy(Failure::Exhausted { last: Some(_), .. }))),
		"{ended:?}"
	);
	assert_eq!(
		kio::clock::now() - started,
		TIMEOUT,
		"the timeout did not end the policy"
	);
	assert!(run.accepts.len() >= 6, "only {} sessions", run.accepts.len());
	run.assert_paced(INITIAL, MAX);
}

/// The default backoff is plain exponential: 200 ms, doubling after every failed attempt
/// (400 ms, 800 ms, 1.6 s, 3.2 s) up to the 5 s cap.
#[kio::test]
async fn the_default_backoff_doubles_from_200ms_to_the_cap() {
	let mut machine = established(policy(Config::default(), &["tcp://peer:1/"]));
	let run = accept(&mut machine, &[("tcp://peer:1/", Peer::Close)], 8).await;
	run.assert_paced(Duration::from_millis(200), Duration::from_secs(5));
}

/// A peer restarting with an empty-URI GOAWAY on every session paces the redials like
/// failures, yet never spends the timeout: each drained session still served.
#[kio::test]
async fn an_immediate_restart_loop_escalates_without_giving_up() {
	const TIMEOUT: Duration = Duration::from_millis(500);
	let mut machine = policy(config(INITIAL, Some(TIMEOUT)), &["tcp://peer:1/"]);
	let run = accept(&mut machine, &[("tcp://peer:1/", Peer::Goaway(""))], 10).await;
	assert!(
		run.accepts[9].1 - run.accepts[0].1 > TIMEOUT * 2,
		"the redials outran the backoff"
	);
	assert!(!run.events.contains(&"retrying"), "a restart is no failure");
	run.assert_paced(INITIAL, MAX);
}

/// Two peers that redirect to each other the moment a session is up are failed attempts:
/// the delay escalates across both, and the timeout ends the policy.
#[kio::test]
async fn an_immediate_redirect_loop_escalates_until_the_timeout() {
	const TIMEOUT: Duration = Duration::from_secs(2);
	let (a, b) = ("tcp://peer:1/", "tcp://peer:2/");
	let started = kio::clock::now();
	let mut machine = policy(config(INITIAL, Some(TIMEOUT)), &[a]);
	let (ended, run) = finish(&mut machine, &[(a, Peer::Goaway(b)), (b, Peer::Goaway(a))]).await;
	let err = ended.expect_err("a redirect loop kept the connection");
	assert!(err.to_string().contains("redirect"), "{err}");
	assert_eq!(
		kio::clock::now() - started,
		TIMEOUT,
		"the timeout did not end the policy"
	);
	assert!(run.accepts.len() >= 6, "only {} sessions", run.accepts.len());
	for (index, (peer, _)) in run.accepts.iter().enumerate() {
		assert_eq!(*peer, url([a, b][index % 2]), "session {index}");
	}
	run.assert_paced(INITIAL, MAX);
}

/// A zero `initial` turns retry waiting off: every redial follows the close at once.
#[kio::test]
async fn a_zero_initial_redials_at_once() {
	let first = kio::clock::now();
	let config = config(Duration::ZERO, Some(Duration::from_secs(1)));
	let mut machine = established(policy(config, &["tcp://peer:1/"]));
	let run = accept(&mut machine, &[("tcp://peer:1/", Peer::Close)], 11).await;
	for (_, at) in &run.accepts {
		assert_eq!(*at, first, "a zero initial waited before a retry");
	}
}

/// A healthy session's drop redials within 50-200 ms by default, rather than the 0.5-1 s a
/// 1 s first delay waited, and a caller that raised `initial` to spare its peer gets that pace.
#[kio::test]
async fn a_healthy_drop_redials_after_a_jittered_initial_delay() {
	let ms = Duration::from_millis;
	for (initial, range) in [(None, ms(50)..=ms(200)), (Some(ms(2_000)), ms(500)..=ms(2_000))] {
		let mut config = Config::default();
		if let Some(initial) = initial {
			config.backoff_mut().initial = initial;
		}
		let mut rig = Rig::new(config);
		rig.expect(&["dial"]).await;
		for _ in 0..8 {
			rig.connect().await;
			rig.expect(&["established"]).await;
			kio::clock::sleep(config.healthy).await;
			let dropped = kio::clock::now();
			rig.close().await;
			rig.expect(&["offline", "dial"]).await;
			let wait = kio::clock::now() - dropped;
			assert!(range.contains(&wait), "redialed after {wait:?}, outside {range:?}");
		}
	}
}

/// The first walk never retries: with no session yet, its failure ends the policy at once with
/// that walk's error, however long the window. Its addresses still fall back in turn, unless
/// one settles it, even for tokens replaced since the dial.
#[kio::test]
async fn the_first_walk_fails_fast() {
	let targets = ["tcp://a:1/", "tcp://b:1/"];
	for (verdict, dials) in [(Verdict::Retry, 2), (Verdict::Settled, 1)] {
		let tokens = auth::Tokens::new(vec!["old".parse().unwrap()]);
		let started = kio::clock::now();
		let mut machine = policy_tokens(config(INITIAL, None), &targets, tokens.clone());
		for target in &targets[..dials] {
			assert_eq!(dial(&mut machine).await.target, url(target));
			tokens.set(vec!["new".parse().unwrap()]);
			machine.failed(kio::clock::now(), TestError::Dial, verdict);
		}
		let ended = expect(&mut machine, &["done"]).await;
		assert!(matches!(ended, Action::Done(Err(TestError::Dial))), "{ended:?}");
		assert_eq!(kio::clock::now(), started, "gave up without waiting");
	}

	let mut direct = Reconnect::<_, TestError>::direct(Config::default(), vec![1, 2], kio::clock::now()).unwrap();
	for target in [1, 2] {
		assert_eq!(dial(&mut direct).await.target, target);
		direct.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	}
	expect(&mut direct, &["done"]).await;
}

/// A first session closed before the peer accepted its credential ends the policy with its
/// close reason, like a failed first walk: it is how a peer refuses a session that is already
/// live. Neither tokens replaced since nor uptime past the healthy bar, no answer on a version
/// that has one, change that.
#[kio::test]
async fn a_first_session_closed_before_acceptance_fails_fast() {
	let healthy = Config::default().healthy;
	for uptime in [healthy / 2, healthy * 10] {
		let tokens = auth::Tokens::new(vec!["old".parse().unwrap()]);
		let mut machine = policy_tokens(config(INITIAL, None), &["tcp://peer:1/"], tokens.clone());
		let mut run = accept(&mut machine, &[("tcp://peer:1/", Peer::Withhold)], 1).await;
		tokens.set(vec!["new".parse().unwrap()]);
		kio::clock::sleep(uptime).await;
		let action = machine.poll(kio::clock::now(), &kio::Waiter::noop());
		assert!(matches!(action, Action::Wait(Some(_))), "{action:?}");
		run.refuse();
		let ended = expect(&mut machine, &["done"]).await;
		assert!(matches!(ended, Action::Done(Err(TestError::Net(_)))), "{ended:?}");
	}
}

/// A first session closed for lack of capacity, unlike any other refusal, backs off and redials
/// until the peer admits one, establishing nothing meanwhile.
#[kio::test]
async fn a_busy_first_session_retries_until_admitted() {
	use crate::SessionError;
	let peer = "tcp://peer:1/";
	let busy = Peer::Refuse(SessionError::TooManyRequests);
	let mut machine = policy(config(INITIAL, None), &[peer]);
	let mut run = accept(&mut machine, &[(peer, busy.clone())], 5).await;
	run.assert_paced(INITIAL, MAX);
	drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |run| {
		run.events.contains(&"established")
	})
	.await;
	assert_eq!(
		run.events,
		["offline", "offline", "offline", "offline", "offline", "established"]
	);

	// A later refusal of any other kind still ends a policy that never established.
	for code in [
		SessionError::Unauthorized,
		SessionError::MalformedAuthToken,
		SessionError::Expired,
	] {
		let mut machine = policy(config(INITIAL, None), &[peer]);
		accept(&mut machine, &[(peer, busy.clone())], 1).await;
		let (ended, run) = finish(&mut machine, &[(peer, Peer::Refuse(code.clone()))]).await;
		assert!(
			matches!(&ended, Err(TestError::Net(Error::Session(got))) if *got == code),
			"{ended:?}"
		);
		assert_eq!(run.dials.len(), 1, "redialed after {code:?}");
	}
}

/// Connecting once and the retry window both still end a policy whose peer stays busy.
#[kio::test]
async fn a_busy_peer_is_bounded() {
	let refusal = crate::SessionError::TooManyRequests;
	for (busy, expected) in [
		(Peer::Refuse(refusal.clone()), Error::from(refusal).to_string()),
		(Peer::Fail(Verdict::Busy), TestError::Dial.to_string()),
	] {
		let peers = [("tcp://peer:1/", busy)];
		let once = Config {
			mode: Mode::Once,
			..Default::default()
		};
		let (ended, run) = finish(&mut policy(once, &["tcp://peer:1/"]), &peers).await;
		assert_eq!((ended.unwrap_err().to_string(), run.dials.len()), (expected.clone(), 1));

		let window = Duration::from_secs(1);
		let started = kio::clock::now();
		let (ended, run) = finish(&mut policy(config(INITIAL, Some(window)), &["tcp://peer:1/"]), &peers).await;
		assert!(
			matches!(&ended, Err(TestError::Policy(Failure::Exhausted { last: Some(last), .. })) if *last == expected),
			"{ended:?}"
		);
		assert!(run.dials.len() > 1);
		assert_eq!(kio::clock::now() - started, window);
	}
}

/// A busy address keeps a first walk worth repeating whichever address fails after it, but not
/// past one whose answer settles the walk.
#[kio::test]
async fn a_busy_address_retries_the_first_walk() {
	for (verdicts, retries) in [
		([Verdict::Busy, Verdict::Retry], true),
		([Verdict::Retry, Verdict::Busy], true),
		([Verdict::Busy, Verdict::Unusable], true),
		([Verdict::Busy, Verdict::Settled], false),
	] {
		let mut machine = policy(config(INITIAL, None), &["tcp://a:1/", "tcp://b:1/"]);
		let mut walk = async |verdicts, end| {
			for verdict in verdicts {
				dial(&mut machine).await;
				machine.failed(kio::clock::now(), TestError::Dial, verdict);
			}
			expect(&mut machine, &[end]).await;
		};
		if retries {
			walk(verdicts, "retrying").await;
			// The next walk starts over: one that finds no busy address fails fast.
			walk([Verdict::Retry, Verdict::Retry], "done").await;
		} else {
			walk(verdicts, "done").await;
		}
	}
}

/// Once established, a session closed for any reason, however soon, and the failed walk after it
/// back off and retry: the policy does not judge the error's kind.
#[kio::test]
async fn an_established_session_closed_for_any_reason_reconnects() {
	for reason in [
		Error::ProtocolViolation,
		Error::Stream(crate::StreamError::Unauthorized),
		Error::Expired,
	] {
		let mut rig = Rig::new(config(INITIAL, None));
		rig.expect(&["dial"]).await;
		let accepted = kio::clock::now();
		rig.connect().await;
		rig.expect(&["established"]).await;
		assert!(
			kio::clock::now() - accepted < Config::default().healthy / 10,
			"the AUTH_OK came late"
		);
		rig.servers[0].abort(reason);
		rig.expect(&["offline", "dial"]).await;
		rig.machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
		rig.expect(&["retrying", "dial"]).await;
	}
}

/// A version that never answers the connection credential (moq-lite-04) keeps the uptime
/// bar: a session closed before it is a refusal, and one that outlives it establishes.
#[kio::test]
async fn a_silent_version_is_established_by_uptime() {
	let bar = Config::default().healthy;
	for healthy in [false, true] {
		let mut rig = Rig::new(config(INITIAL, None));
		rig.expect(&["dial"]).await;
		rig.connect_over(silent()).await;
		kio::clock::sleep(if healthy { bar } else { bar / 2 }).await;
		assert!(
			rig.clients[0].poll_accepted(&kio::Waiter::noop()).is_pending(),
			"moq-lite-04 has no answer to accept with"
		);
		if healthy {
			rig.expect(&["established"]).await;
		}
		rig.servers[0].abort(Error::Stream(crate::StreamError::Unauthorized));
		match rig.expect(&[if healthy { "offline" } else { "done" }]).await {
			Action::Done(res) => assert!(res.is_err()),
			_ => assert!(healthy, "a refusal before the bar was retried"),
		}
	}
}

/// A link on a version that never answers the connection credential.
fn silent() -> Link {
	Link {
		version: "moq-lite-04".parse().unwrap(),
		..Default::default()
	}
}

/// A GOAWAY before any answer establishes the session, whether the version has none to give or
/// the peer withholds it. A delayed next poll still measures handover from the GOAWAY.
#[kio::test]
async fn an_early_goaway_establishes_the_session_it_drains() {
	let withheld = Link {
		withhold: true,
		..Default::default()
	};
	for link in [silent(), withheld] {
		let mut rig = Rig::new(config(INITIAL, None));
		rig.expect(&["dial"]).await;
		let _requests = rig.connect_over(link).await;
		rig.goaway("");
		let Action::Established(established) = rig.expect(&["established"]).await else {
			unreachable!()
		};
		assert!(*established == rig.clients[0], "established another session");
		assert_eq!(rig.machine.session(), Some(&rig.clients[0]));
		let deadline = kio::clock::now().saturating_add(rig.machine.core.config.goaway().handover);
		kio::clock::sleep(Duration::from_millis(1)).await;
		rig.expect(&["migrating"]).await;
		assert_eq!(rig.machine.predecessor().unwrap().1, deadline);
		assert!(
			rig.machine.session().is_none(),
			"the drained session left the live slot"
		);
	}
}

/// A peer that answers the connection credential and has not by the connect deadline fails
/// the dial like a stalled handshake, closing the session: the first ends the policy with the
/// timeout, and once a session was established, the walk retries.
#[kio::test]
async fn an_unanswered_session_times_out_at_the_connect_deadline() {
	let timeout = Config::default().timeout.expect("a default connect deadline");
	for retries in [false, true] {
		let mut machine = policy(config(INITIAL, None), &["tcp://peer:1/"]);
		machine.core.established = retries;
		let run = accept(&mut machine, &[("tcp://peer:1/", Peer::Withhold)], 1).await;
		let started = kio::clock::now();
		let action = expect(&mut machine, &[if retries { "retrying" } else { "done" }]).await;
		assert_eq!(kio::clock::now() - started, timeout, "gave up off the deadline");
		assert!(
			retries
				|| matches!(action, Action::Done(Err(TestError::Policy(Failure::Timeout(after)))) if after == timeout),
			"{action:?}"
		);
		kio::clock::timeout(Duration::from_secs(1), run.servers[0].closed())
			.await
			.expect("the timed out session stayed open");
	}
}

/// The caller words the error of a dial past its deadline, whether the dial never connected or
/// its session went unanswered, and that error is what the retry, the next dial, and giving up
/// report. A dial that was never answered never started, so it keeps the policy's own.
#[kio::test]
async fn an_expired_dial_reports_the_callers_error() {
	const TIMEOUT: Duration = Duration::from_secs(1);
	for stalled in [Peer::Hang, Peer::Withhold] {
		let (dials, failures) = answered(|n| match n {
			2 => Reply::Hold,
			_ => Reply::Sign,
		});
		let mut config = config(Duration::ZERO, Some(TIMEOUT * 3));
		config.timeout = Some(TIMEOUT);
		let seen = Arc::new(Mutex::new(Vec::new()));
		let record = seen.clone();
		let mut machine = established(policy(config, &["tcp://peer:1/"]).with_dials(dials).with_expired(
			move |failure| {
				record.lock().unwrap().push(failure);
				TestError::Dial
			},
		));
		let (ended, _) = finish(&mut machine, &[("tcp://peer:1/", stalled)]).await;
		let last = TestError::Dial.to_string();
		assert!(
			matches!(&ended, Err(TestError::Policy(Failure::Exhausted { last: Some(cause), .. })) if *cause == last),
			"{ended:?}"
		);
		let timeout = Failure::Timeout(TIMEOUT);
		assert_eq!(*seen.lock().unwrap(), [timeout.clone(), timeout.clone()]);
		assert_eq!(*failures.lock().unwrap(), [None, Some(last), Some(timeout.to_string())]);
	}
}

/// A zero window is a real bound, not "unlimited": a retry's failure gives up at once. A
/// peer that keeps serving is unaffected.
#[kio::test]
async fn a_zero_timeout_gives_up_at_the_first_retry() {
	let peer = "tcp://peer:1/";
	let config = config(INITIAL, Some(Duration::ZERO));
	let started = kio::clock::now();
	let (ended, run) = finish(
		&mut established(policy(config, &[peer])),
		&[(peer, Peer::Fail(Verdict::Retry))],
	)
	.await;
	assert!(
		matches!(ended, Err(TestError::Policy(Failure::Exhausted { .. }))),
		"{ended:?}"
	);
	assert_eq!(run.dials, [peer], "the walk dialed once");
	assert_eq!(kio::clock::now(), started, "gave up without waiting");

	let mut machine = policy(config, &[peer]);
	accept(&mut machine, &[(peer, Peer::Serve)], 1).await;
	assert!(machine.session().is_some(), "a zero window refused the first dial");
}

/// The window is checked when a retry's wait ends, not when it began: a poll that comes
/// late, as after the device slept, gives up rather than dialing past the window.
#[kio::test]
async fn a_late_poll_past_the_window_gives_up() {
	let started = kio::clock::now();
	let mut machine = established(policy(
		config(INITIAL, Some(Duration::from_secs(1))),
		&["tcp://peer:1/"],
	));
	dial(&mut machine).await;
	machine.failed(started, TestError::Dial, Verdict::Retry);
	expect(&mut machine, &["retrying"]).await;
	let waiter = kio::Waiter::noop();
	assert!(
		matches!(machine.poll(started, &waiter), Action::Wait(Some(until)) if until <= started.saturating_add(INITIAL))
	);
	let action = machine.poll(started.saturating_add(Duration::from_secs(2)), &waiter);
	assert!(
		matches!(action, Action::Done(Err(TestError::Policy(Failure::Exhausted { .. })))),
		"{action:?}"
	);
}

/// The first address that answers wins, however many dead ones precede it.
#[kio::test]
async fn the_walk_lands_on_the_first_address_that_answers() {
	let peers = [
		("tcp://a:1/", Peer::Fail(Verdict::Retry)),
		("tcp://b:1/", Peer::Fail(Verdict::Unusable)),
		("tcp://c:1/", Peer::Serve),
	];
	let targets = peers.each_ref().map(|(target, _)| *target);
	let started = kio::clock::now();
	let mut machine = policy(Config::default(), &targets);
	let run = accept(&mut machine, &peers, 1).await;
	assert_eq!(run.dials, targets, "every address in order");
	assert_eq!(run.accepts, [(url(targets[2]), started)], "no wait between addresses");
	assert!(machine.session().is_some());
}

/// A black-holed address with a fallback gets the fixed bound; the last one runs to the
/// connect timeout.
#[kio::test]
async fn only_an_address_with_a_fallback_is_bounded() {
	let targets = ["tcp://a:1/", "tcp://b:1/"];
	let mut config = Config::default();
	config.backoff_mut().timeout = Some(Duration::from_secs(1));
	let started = kio::clock::now();
	let mut machine = established(policy(config, &targets));
	let (ended, run) = finish(&mut machine, &targets.map(|target| (target, Peer::Hang))).await;
	assert_eq!(run.events, ["abandon", "abandon", "retrying"]);
	assert_eq!(run.dials, targets, "a walk under way finishes past the retry window");
	let connect = config.timeout.unwrap();
	assert_eq!(kio::clock::now() - started, ATTEMPT + connect);
	// The give-up names the last address's connect timeout as its cause.
	let last = Failure::Timeout(connect).to_string();
	assert!(
		matches!(&ended, Err(TestError::Policy(Failure::Exhausted { last: Some(cause), .. })) if *cause == last),
		"{ended:?}"
	);
}

/// Once established, a settled answer from one address, such as a refused credential, ends the
/// walk instead of being buried by another's transport failure, and retries after a backoff for
/// as long as it repeats.
#[kio::test]
async fn a_settled_answer_stops_the_walk() {
	let (a, b) = ("tcp://a:1/", "tcp://b:1/");
	let peers = [(a, Peer::Fail(Verdict::Settled)), (b, Peer::Serve)];
	let mut machine = established(policy(config(INITIAL, None), &[a, b]));
	let mut run = Run::default();
	drive(&mut machine, &peers, &mut run, |run| run.dials.len() == 4).await;
	assert_eq!(run.dials, [a; 4], "the walk went past the answer");
	assert_eq!(run.events, ["retrying"; 3]);
}

/// One unusable address must not turn another's transient failure terminal, but a walk
/// with nothing else ends on it.
#[kio::test]
async fn an_unusable_address_ends_only_a_walk_without_hope() {
	let peers = [
		("tcp://a:1/", Peer::Fail(Verdict::Retry)),
		("tcp://b:1/", Peer::Fail(Verdict::Unusable)),
	];
	let mut machine = established(policy(config(INITIAL, None), &["tcp://a:1/", "tcp://b:1/"]));
	let mut run = Run::default();
	drive(&mut machine, &peers, &mut run, |run| run.dials.len() == 4).await;
	assert_eq!(run.events, ["retrying"], "an unlimited window keeps retrying");

	let started = kio::clock::now();
	let mut machine = established(policy(config(INITIAL, None), &["tcp://b:1/"]));
	let (ended, _) = finish(&mut machine, &peers).await;
	assert!(matches!(ended, Err(TestError::Dial)), "{ended:?}");
	assert_eq!(kio::clock::now(), started, "ended without waiting");
}

/// A dial the peer refuses before any session answers the connection credential it carried, and
/// settles the walk at that address. Before any session that ends the policy at once; after one,
/// the next dial presents the credential again, which reads as unanswered until its peer answers.
#[kio::test]
async fn a_refused_dial_answers_its_connection_credential() {
	let targets = ["tcp://a:1/", "tcp://b:1/"];
	let refusal = || Error::Session(crate::SessionError::Unauthorized);
	for retries in [false, true] {
		let tokens = auth::Tokens::new(vec!["primary".parse().unwrap(), "extra".parse().unwrap()]);
		let primary = tokens.watch(&"primary".parse().unwrap());
		let mut machine = policy_tokens(config(INITIAL, None), &targets, tokens.clone());
		machine.core.established = retries;
		assert_eq!(dial(&mut machine).await.target, url(targets[0]));
		machine.refused(kio::clock::now(), TestError::Dial, refusal());
		let status = primary.peek();
		assert!(
			matches!(
				status.verdict,
				Some(Err(Error::Session(crate::SessionError::Unauthorized)))
			),
			"{status:?}"
		);
		assert_eq!(status.grant, None);
		assert!(
			tokens.watch(&"extra".parse().unwrap()).peek().verdict.is_none(),
			"a token the dial never carried was answered"
		);
		if !retries {
			let ended = expect(&mut machine, &["done"]).await;
			assert!(matches!(ended, Action::Done(Err(TestError::Dial))), "{ended:?}");
			continue;
		}
		expect(&mut machine, &["retrying"]).await;
		assert_eq!(dial(&mut machine).await.target, url(targets[0]), "the walk went on");
		assert!(primary.peek().verdict.is_none(), "the new dial kept the old refusal");
	}

	let tokens = auth::Tokens::new(vec!["only".parse().unwrap()]);
	let mut machine = policy_tokens(config(INITIAL, None), &targets, tokens.clone());
	dial(&mut machine).await;
	machine.refused(kio::clock::now(), TestError::Dial, refusal());
	let answer = tokens.answered().await;
	assert!(
		matches!(answer, Err(Error::Session(crate::SessionError::Unauthorized))),
		"{answer:?}"
	);
}

/// Ending the tokens' handle ends the policy at its next walk, rather than redialing
/// sessions the handle refuses.
#[kio::test]
async fn an_ended_auth_handle_ends_the_policy() {
	let peers = [("tcp://peer:1/", Peer::Serve)];
	let tokens = auth::Tokens::new(Vec::new());
	let mut machine = established(policy_tokens(config(INITIAL, None), &["tcp://peer:1/"], tokens.clone()));
	let mut run = accept(&mut machine, &peers, 1).await;
	tokens.handle().abort(Error::Stream(crate::StreamError::App(9)));
	run.servers.clear();
	let (ended, run) = finish(&mut machine, &peers).await;
	assert!(
		matches!(ended, Err(TestError::Net(Error::Stream(crate::StreamError::App(9))))),
		"{ended:?}"
	);
	assert!(run.accepts.is_empty(), "redialed on an ended auth handle");
}

const FIRST: &str = "https://peer:1/";
const SECOND: &str = "https://peer:2/";
const REDIRECT: &str = "https://peer:4443/";
const REDIRECT_JWT: &str = "https://peer:4443/?jwt=fresh";

fn urls(targets: &[&str]) -> Vec<Url> {
	targets.iter().map(|target| url(target)).collect()
}

/// A caller URL cannot carry even an empty `jwt` parameter beside fixed tokens, while a
/// peer-supplied redirect may carry its own credential beside those tokens.
#[kio::test]
async fn caller_jwt_with_tokens_is_refused_but_redirect_jwt_is_allowed() {
	for target in ["https://peer:1/?jwt=", "https://peer:1/?jwt=caller"] {
		let tokens = auth::Tokens::new(vec!["configured".parse().unwrap()]);
		let mut machine = policy_tokens(config(INITIAL, None), &[target], tokens);
		let action = expect(&mut machine, &["done"]).await;
		assert!(
			matches!(action, Action::Done(Err(TestError::Policy(Failure::UrlJwtWithTokens)))),
			"{action:?}"
		);
	}
	let mut machine = policy(config(INITIAL, None), &["https://peer:1/?jwt=caller"]).with_dials(Dials::new());
	let action = expect(&mut machine, &["done"]).await;
	assert!(matches!(
		action,
		Action::Done(Err(TestError::Policy(Failure::UrlJwtWithTokens)))
	));
	let tokens = auth::Tokens::new(vec!["configured".parse().unwrap()]);
	let mut machine = policy_tokens(config(INITIAL, None), &[FIRST], tokens);
	assert_eq!(
		machine.set_targets(urls(&["https://peer:2/?jwt=updated"])),
		Err(ConfigError::UrlJwtWithTokens)
	);

	let tokens = auth::Tokens::new(vec!["configured".parse().unwrap()]);
	let mut rig = Rig::over(policy_tokens(config(INITIAL, None), &[FIRST], tokens));
	rig.expect(&["dial"]).await;
	rig.connect().await;
	rig.expect(&["established"]).await;
	kio::clock::sleep(config(INITIAL, None).healthy * 2).await;
	rig.goaway(REDIRECT_JWT);
	rig.expect(&["migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(REDIRECT_JWT));
}

/// Tokens set while a walk is under way refuse its next target when that caller URL carries a
/// `jwt`, before it is dialed.
#[kio::test]
async fn tokens_set_mid_walk_refuse_a_later_jwt_target() {
	let tokens = auth::Tokens::new(Vec::new());
	let mut machine = policy_tokens(
		config(INITIAL, None),
		&[FIRST, "https://peer:2/?jwt=caller"],
		tokens.clone(),
	);
	assert_eq!(dial(&mut machine).await.target(), &url(FIRST));
	tokens.set(vec!["configured".parse().unwrap()]);
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	let action = expect(&mut machine, &["done"]).await;
	assert!(
		matches!(action, Action::Done(Err(TestError::Policy(Failure::UrlJwtWithTokens)))),
		"{action:?}"
	);
}

/// Tokens set while a session serves on a fallback stop its probes when its caller URL carries a
/// `jwt`, but not when a peer's redirect does. The session serves on, and clearing the tokens
/// brings the probes back.
#[kio::test]
async fn tokens_beside_a_jwt_skip_probes_unless_a_peer_redirected() {
	let token = || vec!["configured".parse().unwrap()];
	let tokens = auth::Tokens::new(Vec::new());
	let machine = policy_tokens(config(INITIAL, None), &["https://peer:1/?jwt=caller"], tokens.clone());
	let mut rig = Rig::over(machine);
	rig.expect(&["dial"]).await;
	rig.connect().await;
	rig.machine.fallback(kio::clock::now());
	rig.expect(&["established"]).await;
	tokens.set(token());
	let skipped = kio::clock::timeout(Duration::from_secs(600), next(&mut rig.machine)).await;
	assert!(skipped.is_err(), "{skipped:?}");
	tokens.set(Vec::new());
	probe(&mut rig.machine).await;

	let tokens = auth::Tokens::new(token());
	let mut rig = Rig::over(policy_tokens(config(INITIAL, None), &[FIRST], tokens));
	rig.expect(&["dial"]).await;
	rig.connect().await;
	rig.expect(&["established"]).await;
	kio::clock::sleep(config(INITIAL, None).healthy * 2).await;
	rig.goaway(REDIRECT_JWT);
	rig.expect(&["migrating", "dial"]).await;
	rig.connect().await;
	rig.machine.fallback(kio::clock::now());
	rig.expect(&["established", "retired", "probe"]).await;
}

/// A rig over `targets`, serving the last after failing to dial the others, past the healthy bar.
async fn serving(config: Config, switch: TargetSwitch, targets: &[&str]) -> Rig {
	let mut rig = Rig::over(policy(config, targets).with_target_switch(switch));
	for (index, target) in targets.iter().enumerate() {
		assert_eq!(dial(&mut rig.machine).await.target(), &url(target));
		if index + 1 < targets.len() {
			rig.machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
		}
	}
	rig.connect().await;
	rig.expect(&["established"]).await;
	kio::clock::sleep(config.healthy * 2).await;
	rig
}

/// One serving at [`REDIRECT`], where the peer at [`FIRST`] sent it, past the healthy bar.
async fn redirected(switch: TargetSwitch) -> Rig {
	let config = config(INITIAL, None);
	let mut rig = serving(config, switch, &[FIRST]).await;
	rig.goaway(REDIRECT);
	rig.expect(&["migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(REDIRECT));
	rig.connect().await;
	rig.expect(&["established", "retired"]).await;
	kio::clock::sleep(config.healthy * 2).await;
	rig
}

/// An empty list is refused, changing nothing, and a list set before the first poll is the one
/// walked. Nothing was dialed yet, so nothing is abandoned.
#[kio::test]
async fn target_updates_replace_a_walk_before_it_starts() {
	let mut machine = policy(config(INITIAL, None), &[FIRST]);
	assert_eq!(machine.set_targets(Vec::new()), Err(ConfigError::Empty));
	assert_eq!(machine.targets(), urls(&[FIRST]));
	machine.set_targets(urls(&[SECOND])).unwrap();
	assert_eq!(machine.targets(), urls(&[SECOND]));
	assert_eq!(dial(&mut machine).await.target(), &url(SECOND));
}

/// An update hands a live session over only when the list leaves its target out, or under
/// [`TargetSwitch::Failback`] when one is newly ahead of it.
#[kio::test]
async fn a_target_update_moves_only_a_session_it_gives_up() {
	const PREFERRED: &str = "https://peer:3/";
	use TargetSwitch::{Failback, Keep};
	for (switch, list, moves) in [
		(Keep, &[SECOND][..], false),
		(Keep, &[SECOND, FIRST], false),
		(Keep, &[PREFERRED, SECOND], false),
		(Keep, &[FIRST], true),
		// The walk already passed the first address over.
		(Failback, &[FIRST, SECOND, PREFERRED], false),
		(Failback, &[SECOND, FIRST], false),
		(Failback, &[PREFERRED, SECOND], true),
		(Failback, &[FIRST, PREFERRED, SECOND], true),
		(Failback, &[PREFERRED], true),
	] {
		let mut rig = serving(config(INITIAL, None), switch, &[FIRST, SECOND]).await;
		rig.machine.set_targets(urls(list)).unwrap();
		match moves {
			false => assert_eq!(rig.waits(), None, "{switch:?} {list:?}"),
			true => {
				rig.expect(&["migrating"]).await;
				assert_eq!(dial(&mut rig.machine).await.target(), &url(list[0]));
			}
		}
	}
}

/// An address that leaves the list and returns is newly preferred, though the walk to the live
/// session once passed it over.
#[kio::test]
async fn a_restored_target_fails_back() {
	let mut rig = serving(config(INITIAL, None), TargetSwitch::Failback, &[FIRST, SECOND]).await;
	rig.machine.set_targets(urls(&[SECOND])).unwrap();
	assert_eq!(rig.waits(), None);
	rig.machine.set_targets(urls(&[FIRST, SECOND])).unwrap();
	rig.expect(&["migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(FIRST));
}

#[kio::test]
async fn redial_wakes_backoff_without_extending_the_retry_window() {
	let mut machine = established(policy(config(INITIAL, Some(INITIAL)), &[FIRST]));
	dial(&mut machine).await;
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	expect(&mut machine, &["retrying"]).await;
	let now = kio::clock::now();
	machine.redial();
	assert_eq!(dial(&mut machine).await.target(), &url(FIRST));
	assert_eq!(kio::clock::now(), now);
	machine.failed(now, TestError::Dial, Verdict::Retry);
	expect(&mut machine, &["retrying"]).await;
	kio::clock::sleep(INITIAL).await;
	machine.redial();
	expect(&mut machine, &["done"]).await;
	machine.redial();
	assert!(matches!(
		machine.poll(kio::clock::now(), &kio::Waiter::noop()),
		Action::Wait(None)
	));
}

#[kio::test]
async fn redial_leaves_an_in_flight_dial_to_finish_past_the_window() {
	let mut rig = Rig::new(config(INITIAL, Some(INITIAL)));
	rig.expect(&["dial"]).await;
	let deadline = rig.waits();
	kio::clock::sleep(INITIAL).await;
	rig.machine.redial();
	assert_eq!(rig.waits(), deadline);
	rig.connect().await;
	rig.expect(&["established"]).await;
}

#[kio::test]
async fn redial_honors_a_redirect_before_the_credential_answer() {
	let mut rig = Rig::new(config(INITIAL, None));
	rig.expect(&["dial"]).await;
	let _held = rig
		.connect_over(Link {
			withhold: true,
			..Default::default()
		})
		.await;
	rig.goaway(REDIRECT);
	let draining = rig.clients[0].draining();
	kio::wait(|waiter| draining.poll(waiter)).await.unwrap();
	rig.machine.redial();
	// The early redirect still pays the normal backoff for a young session.
	rig.expect(&["established", "migrating", "retrying"]).await;
	assert!(rig.waits().unwrap() > kio::clock::now());
	assert_eq!(dial(&mut rig.machine).await.target(), &url(REDIRECT));
}

#[kio::test]
async fn redial_restarts_a_redirected_dial_and_keeps_its_predecessor() {
	let mut rig = serving(config(INITIAL, None), TargetSwitch::Keep, &[FIRST]).await;
	rig.goaway(REDIRECT);
	rig.expect(&["migrating", "dial"]).await;
	rig.machine.redial();
	rig.machine.redial();
	rig.expect(&["abandon"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(REDIRECT));
	assert_eq!(rig.machine.predecessor().unwrap().0, &rig.clients[0]);
	rig.connect().await;
	rig.expect(&["established", "retired"]).await;
}

/// Replacing targets during backoff starts the replacement walk without waiting for the old
/// delay, under a fresh retry window.
#[kio::test]
async fn a_target_update_wakes_backoff() {
	let timeout = Duration::from_secs(1);
	let mut machine = established(policy(config(Duration::from_secs(60), Some(timeout)), &[FIRST]));
	machine.core.config.backoff_mut().max = None;
	machine.core.retry.delay = Duration::from_secs(60);
	dial(&mut machine).await;
	kio::clock::sleep(timeout * 9 / 10).await;
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	expect(&mut machine, &["retrying"]).await;
	let updated = kio::clock::now();
	machine.set_targets(urls(&[SECOND])).unwrap();
	assert_eq!(dial(&mut machine).await.target(), &url(SECOND));
	assert_eq!(kio::clock::now(), updated);
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	expect(&mut machine, &["retrying", "done"]).await;
	assert_eq!(updated.elapsed(), timeout, "the old window ended the new walk");
}

/// An update drops the dial in flight, whose late answer changes nothing. Setting the same list
/// again leaves the dial alone, even one following a redirect, and a dial still being signed is
/// dropped without the caller hearing of it.
#[kio::test]
async fn a_target_update_restarts_the_dial_in_flight() {
	let mut rig = Rig::new(config(INITIAL, None));
	rig.expect(&["dial"]).await;
	rig.machine.set_targets(urls(&[FIRST])).unwrap();
	assert!(rig.waits().is_some());

	rig.machine.set_targets(urls(&[SECOND])).unwrap();
	rig.connect().await;
	assert!(rig.machine.session().is_none(), "kept a session to a replaced target");
	rig.expect(&["abandon"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(SECOND));

	let mut rig = serving(config(INITIAL, None), TargetSwitch::Keep, &[FIRST]).await;
	rig.goaway(REDIRECT);
	rig.expect(&["migrating", "dial"]).await;
	rig.machine.set_targets(urls(&[FIRST])).unwrap();
	assert_eq!(rig.machine.targets(), urls(&[REDIRECT]));
	assert!(rig.waits().is_some());

	let dials = Dials::new();
	let mut machine = policy(config(INITIAL, None), &[FIRST]).with_dials(dials.clone());
	assert!(matches!(
		machine.poll(kio::clock::now(), &kio::Waiter::noop()),
		Action::Wait(_)
	));
	machine.set_targets(urls(&[SECOND])).unwrap();
	assert!(matches!(
		machine.poll(kio::clock::now(), &kio::Waiter::noop()),
		Action::Wait(_)
	));
	let asked = loop {
		let dial = dials.next().await.expect("a dial");
		if dial.url() == &url(SECOND) {
			break dial;
		}
	};
	asked.present(Vec::new());
	assert_eq!(dial(&mut machine).await.target(), &url(SECOND));
}

/// A session yet to be established is dropped with its target, and one whose target stays times
/// out into the whole new list, before the policy fails fast.
#[kio::test]
async fn a_target_update_reaches_a_session_yet_to_be_established() {
	let config = config(INITIAL, None);
	for list in [&[SECOND][..], &[SECOND, FIRST]] {
		let mut rig = Rig::new(config);
		rig.expect(&["dial"]).await;
		let _held = rig
			.connect_over(Link {
				withhold: true,
				..Default::default()
			})
			.await;
		assert!(rig.waits().is_some());
		let updated = kio::clock::now();
		rig.machine.set_targets(urls(list)).unwrap();
		assert_eq!(dial(&mut rig.machine).await.target(), &url(SECOND));
		assert_eq!(kio::clock::now() == updated, list.len() == 1, "{list:?}");
		rig.clients[0].closed().await;
	}
}

/// A session a listed target's peer redirected stays through every update that still lists that
/// target, and no longer.
#[kio::test]
async fn a_redirected_session_stays_while_its_origin_is_listed() {
	for switch in [TargetSwitch::Keep, TargetSwitch::Failback] {
		let mut rig = redirected(switch).await;
		for list in [&[FIRST, SECOND][..], &[FIRST, "https://peer:3/"]] {
			rig.machine.set_targets(urls(list)).unwrap();
			assert_eq!(rig.waits(), None, "{switch:?} {list:?}");
		}
		assert!(rig.machine.session().is_some());
		rig.machine.set_targets(urls(&[SECOND])).unwrap();
		rig.expect(&["migrating"]).await;
		assert_eq!(dial(&mut rig.machine).await.target(), &url(SECOND));
	}
}

/// An address the walk passed over before the redirect is no reason to leave where it led.
#[kio::test]
async fn a_redirect_keeps_what_its_walk_passed_over() {
	const ADDED: &str = "https://peer:3/";
	let config = config(INITIAL, None);
	let mut rig = serving(config, TargetSwitch::Failback, &[FIRST, SECOND]).await;
	rig.goaway(REDIRECT);
	rig.expect(&["migrating", "dial"]).await;
	rig.connect().await;
	rig.expect(&["established", "retired"]).await;
	kio::clock::sleep(config.healthy * 2).await;
	rig.machine.set_targets(urls(&[FIRST, SECOND, ADDED])).unwrap();
	assert_eq!(rig.waits(), None);
	rig.machine.set_targets(urls(&[ADDED, FIRST, SECOND])).unwrap();
	rig.expect(&["migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(ADDED));
}

/// A redirect to an address already listed changes no rank: an update that only adds a fallback
/// never returns the session to the peer that sent it away, nor to one ahead of both.
#[kio::test]
async fn a_redirect_to_a_listed_target_keeps_its_rank() {
	const BETWEEN: &str = "https://peer:3/";
	let config = config(INITIAL, None);
	for list in [&[FIRST][..], &[FIRST, REDIRECT], &[FIRST, BETWEEN, REDIRECT]] {
		let machine = policy(config, list).with_target_switch(TargetSwitch::Failback);
		let mut rig = Rig::over(machine);
		rig.expect(&["dial"]).await;
		rig.connect().await;
		rig.expect(&["established"]).await;
		kio::clock::sleep(config.healthy * 2).await;
		rig.goaway(REDIRECT);
		rig.expect(&["migrating", "dial"]).await;
		rig.connect().await;
		rig.expect(&["established", "retired"]).await;
		kio::clock::sleep(config.healthy * 2).await;

		let mut wider = urls(list);
		if !list.contains(&REDIRECT) {
			wider.push(url(REDIRECT));
		}
		wider.push(url(SECOND));
		rig.machine.set_targets(wider.clone()).unwrap();
		assert_eq!(rig.waits(), None, "{list:?}");

		// One that was never ahead of it still counts.
		wider.insert(0, url("https://peer:5/"));
		rig.machine.set_targets(wider).unwrap();
		rig.expect(&["migrating"]).await;
	}
}

/// A caller that lists the redirected address itself no longer needs the one that led there, and
/// one listed ahead of it later is preferred.
#[kio::test]
async fn a_listed_redirect_becomes_the_target() {
	for switch in [TargetSwitch::Keep, TargetSwitch::Failback] {
		let mut rig = redirected(switch).await;
		rig.machine.set_targets(urls(&[REDIRECT])).unwrap();
		assert_eq!(rig.waits(), None);
		rig.machine.set_targets(urls(&[SECOND, REDIRECT])).unwrap();
		if switch == TargetSwitch::Keep {
			assert_eq!(rig.waits(), None);
			continue;
		}
		rig.expect(&["migrating"]).await;
		assert_eq!(dial(&mut rig.machine).await.target(), &url(SECOND));
	}
}

/// A session given up while its predecessor still drains leaves once that is gone, through later
/// updates that don't take it back.
#[kio::test]
async fn a_failback_waits_for_a_draining_predecessor() {
	const PREFERRED: &str = "https://peer:3/";
	for taken_back in [false, true] {
		let mut rig = Rig::over(policy(config(INITIAL, None), &[FIRST]).with_target_switch(TargetSwitch::Failback));
		rig.expect(&["dial"]).await;
		rig.connect_busy(Link::default()).await;
		rig.expect(&["established"]).await;
		kio::clock::sleep(Duration::from_secs(2)).await;
		rig.goaway("");
		rig.expect(&["migrating", "dial"]).await;
		rig.connect().await;
		rig.expect(&["established"]).await;

		rig.machine.set_targets(urls(&[PREFERRED, FIRST])).unwrap();
		assert!(rig.waits().is_some(), "left over a draining predecessor");
		let list = match taken_back {
			false => &[PREFERRED, FIRST, SECOND][..],
			true => &[FIRST, SECOND],
		};
		rig.machine.set_targets(urls(list)).unwrap();
		assert!(rig.waits().is_some(), "left over a draining predecessor");
		rig.expect(&["retired"]).await;
		if taken_back {
			assert_eq!(rig.waits(), None);
			continue;
		}
		rig.expect(&["migrating"]).await;
		assert_eq!(dial(&mut rig.machine).await.target(), &url(PREFERRED));
	}
}

/// An update that keeps the live session keeps a handover asked for too.
#[kio::test]
async fn a_target_update_keeps_a_pending_handover() {
	let mut rig = serving(config(INITIAL, None), TargetSwitch::Keep, &[FIRST]).await;
	rig.machine.handover();
	rig.machine.set_targets(urls(&[FIRST, SECOND])).unwrap();
	rig.expect(&["migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(FIRST));
}

/// The peer of a session an update gave up cannot send the policy elsewhere, whether its redirect
/// comes before the session leaves or after.
#[kio::test]
async fn a_replaced_target_cannot_redirect() {
	for (switch, list) in [
		(TargetSwitch::Keep, &[SECOND][..]),
		(TargetSwitch::Failback, &[SECOND, FIRST]),
	] {
		for early in [false, true] {
			let mut rig = serving(config(INITIAL, None), switch, &[FIRST]).await;
			rig.machine.set_targets(urls(list)).unwrap();
			if !early {
				rig.expect(&["migrating", "dial"]).await;
			}
			rig.goaway(REDIRECT);
			let goaway = rig.clients[0].draining();
			kio::wait(|waiter| goaway.poll(waiter)).await.unwrap();
			if early {
				rig.expect(&["migrating"]).await;
				assert_eq!(dial(&mut rig.machine).await.target(), &url(SECOND));
			}
			assert!(rig.waits().is_some(), "{switch:?} early={early}: dropped the dial");
			assert_eq!(rig.machine.targets(), urls(list));
		}
	}
}

/// Nor can the peer of a session that left before the update, once the update starts a walk of its
/// own.
#[kio::test]
async fn a_target_update_outranks_a_predecessors_late_redirect() {
	for list in [&[SECOND][..], &[SECOND, FIRST]] {
		let mut rig = serving(config(INITIAL, None), TargetSwitch::Keep, &[FIRST]).await;
		rig.machine.handover();
		rig.expect(&["migrating", "dial"]).await;
		rig.machine.set_targets(urls(list)).unwrap();
		rig.expect(&["abandon", "dial"]).await;
		rig.goaway(REDIRECT);
		let goaway = rig.clients[0].draining();
		kio::wait(|waiter| goaway.poll(waiter)).await.unwrap();
		assert!(rig.waits().is_some(), "{list:?}: dropped the dial");
		assert_eq!(rig.machine.targets(), urls(list));
	}
}

/// A probe in flight, even one with no deadline, outlives an update that keeps its session and is
/// abandoned by one that doesn't.
#[kio::test]
async fn a_target_update_abandons_only_the_probe_of_a_session_it_gives_up() {
	let config = Config {
		timeout: None,
		..config(INITIAL, None)
	};
	let mut rig = Rig::fallback(config).await;
	probe(&mut rig.machine).await;
	rig.machine.set_targets(urls(&[SECOND, FIRST])).unwrap();
	assert_eq!(rig.waits(), None);
	assert!(rig.machine.probed(kio::clock::now(), Ok(())));
	rig.expect(&["migrating"]).await;
	// The handshake is with the probed address, wherever the new list puts it.
	rig.connect().await;
	rig.expect(&["established"]).await;
	assert_eq!(rig.machine.targets(), urls(&[SECOND, FIRST]));

	let mut rig = Rig::fallback(config).await;
	probe(&mut rig.machine).await;
	rig.machine.set_targets(urls(&[SECOND])).unwrap();
	assert!(!rig.machine.probed(kio::clock::now(), Ok(())));
	rig.expect(&["abandon", "migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(SECOND));
}

/// A fallback session given up and taken back before it could leave probes again.
#[kio::test]
async fn a_session_taken_back_still_probes() {
	let mut rig = Rig::fallback(config(INITIAL, None)).await;
	probe(&mut rig.machine).await;
	rig.machine.set_targets(urls(&[SECOND])).unwrap();
	rig.machine.set_targets(urls(&[FIRST, SECOND])).unwrap();
	rig.expect(&["abandon", "probe"]).await;
	assert!(rig.machine.probed(kio::clock::now(), Ok(())));
	rig.expect(&["migrating"]).await;
}

/// A redirected session probes the address it is on, not the one that led there, and a handshake
/// that fails after the probe returns to the caller's list.
#[kio::test]
async fn a_redirected_session_probes_its_own_address() {
	let mut rig = redirected(TargetSwitch::Keep).await;
	rig.machine.fallback(kio::clock::now());
	rig.machine.set_targets(urls(&[FIRST, SECOND])).unwrap();
	let Action::Probe(attempt) = rig.expect(&["probe"]).await else {
		unreachable!("named above");
	};
	assert_eq!(attempt.target(), &url(REDIRECT));
	assert!(rig.machine.probed(kio::clock::now(), Ok(())));
	assert_eq!(rig.machine.targets(), urls(&[REDIRECT]));
	rig.machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	rig.expect(&["migrating", "retrying"]).await;
	assert_eq!(dial(&mut rig.machine).await.target(), &url(FIRST));
}

/// Connecting once, a GOAWAY ends the policy cleanly under every restart policy, a close ends it
/// with its reason, and a failed dial is not retried.
#[kio::test]
async fn connecting_once_ends_with_the_session() {
	for restart in [Restart::Redial, Restart::Handoff] {
		let config = Config {
			mode: Mode::Once,
			..Default::default()
		};
		for peer in [Peer::Goaway(""), Peer::Close, Peer::Fail(Verdict::Retry)] {
			let peers = [("tcp://peer:1/", peer)];
			let (ended, run) = finish(&mut policy(config, &["tcp://peer:1/"]), &peers).await;
			assert!(
				matches!(
					(&peers[0].1, &ended),
					(Peer::Goaway(_), Ok(()))
						| (Peer::Close, Err(TestError::Net(_)))
						| (Peer::Fail(_), Err(TestError::Dial))
				),
				"{restart:?}: {ended:?}"
			);
			assert_eq!(run.dials.len(), 1, "{restart:?} redialed");
		}
	}
}

/// A target that dials fixed socket addresses.
#[derive(Clone)]
struct Fixed(Url);

impl From<Url> for Fixed {
	fn from(url: Url) -> Self {
		Self(url)
	}
}

impl Target for Fixed {
	fn url(&self) -> &Url {
		&self.0
	}

	fn fixed(&self) -> bool {
		true
	}
}

/// A redirect the policy cannot follow ends it rather than redialing the address the peer leaves:
/// one of a target dialing fixed socket addresses, or one the policy refuses, which a handover
/// asked for before the policy read the GOAWAY must not hide.
#[kio::test]
async fn a_refused_redirect_is_terminal() {
	let peer = "moqt://relay.example:4443/";
	let mut fixed = Reconnect::new(
		Config::default(),
		vec![Fixed(url(peer))],
		auth::Tokens::new(Vec::new()),
		kio::clock::now(),
	)
	.unwrap();
	let (ended, _) = finish(&mut fixed, &[(peer, Peer::Goaway("moqt://relay.example:5443/"))]).await;
	assert!(matches!(ended, Err(TestError::Policy(Failure::Fixed))), "{ended:?}");

	for handover in [false, true] {
		let mut rig = Rig::over(policy(Config::default(), &[peer]));
		rig.expect(&["dial"]).await;
		rig.connect().await;
		rig.expect(&["established"]).await;
		rig.goaway("moqt://elsewhere.example/");
		kio::clock::sim::idle().await;
		if handover {
			rig.machine.handover();
		}
		let ended = rig.expect(&["done"]).await;
		assert!(
			matches!(ended, Action::Done(Err(TestError::Policy(Failure::Refused(_))))),
			"{ended:?}"
		);
	}
}

/// A healthy session's GOAWAY migrates at once to the named address, and the drained
/// predecessor closes as soon as the replacement serves and it carries nothing.
#[kio::test]
async fn a_healthy_goaway_hands_over_to_the_redirect() {
	let (a, b) = ("tcp://peer:1/", "tcp://peer:2/");
	let mut machine = policy(Config::default(), &[a]);
	let mut run = accept(&mut machine, &[(a, Peer::Serve)], 1).await;

	// Past the healthy bar, the GOAWAY is a handover, not a failure.
	drive(&mut machine, &[], &mut run, |run| !run.events.is_empty()).await;
	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::redirect(b)).unwrap();
	let migrated = kio::clock::now();
	drive(&mut machine, &[(b, Peer::Serve)], &mut run, |run| {
		run.events.contains(&"retired")
	})
	.await;
	assert_eq!(run.accepts[1], (url(b), migrated), "migrated without a backoff");
	assert_eq!(
		run.events,
		["established", "migrating", "established", "retired"],
		"a replacement serves, so nothing went offline"
	);
	assert!(machine.predecessor().is_none());
	assert!(machine.session().is_some());

	// The redirect target dies and stays down: one failed dial drops it, and the next
	// walk returns to the configured address, which still answers.
	run.servers.clear();
	let peers = [(a, Peer::Serve), (b, Peer::Fail(Verdict::Retry))];
	let run = accept(&mut machine, &peers, 1).await;
	assert_eq!(
		run.dials,
		[b, a],
		"one failed dial to the dead target, then the configured one"
	);
	assert_eq!(machine.targets(), [url(a)]);
}

/// A replacement the peer has not yet accepted does not serve: a predecessor whose peer closes it
/// meanwhile leaves the connection offline, and the replacement reports
/// [`Action::Established`] only once the peer answers, however long that takes.
#[kio::test]
async fn an_unanswered_replacement_does_not_serve() {
	const DRAIN: Duration = Duration::from_secs(5);
	let mut config = Config::default();
	config.goaway_mut().handover = Duration::from_millis(500);
	let mut rig = Rig::healthy_deadline(config, false).await;
	rig.drain(DRAIN);
	let drained = kio::clock::now();
	rig.expect(&["migrating", "dial"]).await;
	let link = Link {
		withhold: true,
		..Default::default()
	};
	let mut requests = rig.connect_over(link).await.unwrap();
	let offline = rig.expect(&["retired", "offline"]).await;
	assert!(matches!(offline, Action::Offline(None)), "{offline:?}");
	assert_eq!(
		kio::clock::now() - drained,
		DRAIN,
		"the only serving session closed early"
	);
	kio::clock::sleep(config.healthy * 10).await;
	assert!(rig.waits().is_some(), "established by uptime");

	let request = kio::wait(|waiter| requests.poll_next(waiter))
		.await
		.expect("the credential");
	let _issued = request.accept(auth::Grant::all());
	rig.expect(&["established"]).await;
}

/// A drained session with no replacement up serves until its peer closes it, however long past our
/// window, and retiring then leaves the connection offline: a replacement that connects right then
/// does not serve until it is established, so the offline already queued is still reported first.
#[kio::test]
async fn an_unreplaced_session_serves_until_its_peer_closes_it() {
	const DRAIN: Duration = Duration::from_secs(5);
	for named in [true, false] {
		let mut config = Config::default();
		config.goaway_mut().handover = Duration::from_millis(500);
		let mut rig = match named {
			true => Rig::healthy_deadline(config, true).await,
			false => Rig::healthy(config, true).await,
		};
		rig.drain(DRAIN);
		let drained = kio::clock::now();
		rig.expect(&["migrating", "dial", "retired"]).await;
		assert_eq!(kio::clock::now() - drained, DRAIN);
		rig.connect().await;
		rig.expect(&["offline", "established"]).await;
		assert!(rig.machine.session().is_some());
	}
}

/// A drained session whose replacement never answers serves past our window, but no longer than
/// the redials: giving up lets it go.
#[kio::test]
async fn an_unreplaced_session_ends_once_the_redials_give_up() {
	const WINDOW: Duration = Duration::from_secs(60);
	let mut config = config(INITIAL, Some(WINDOW));
	config.goaway_mut().handover = Duration::from_millis(500);
	let mut rig = Rig::healthy(config, true).await;
	rig.goaway("");
	let drained = kio::clock::now();
	rig.expect(&["migrating", "dial"]).await;
	loop {
		let action = next(&mut rig.machine).await;
		if rig.machine.predecessor().is_none() {
			let after = drained.elapsed();
			assert!(after >= WINDOW, "let go after {after:?}, at {}", name(&action));
		}
		if let Action::Done(ended) = action {
			let exhausted = matches!(ended, Err(TestError::Policy(Failure::Exhausted { .. })));
			assert!(exhausted, "{ended:?}");
			break;
		}
	}
	assert!(rig.machine.predecessor().is_none());
}

/// Once a replacement serves, a predecessor that never empties ends at the sooner of our window
/// from then and the deadline its peer named.
#[kio::test]
async fn a_replaced_session_ends_at_the_sooner_deadline() {
	const HANDOVER: Duration = Duration::from_secs(2);
	const SLOW: Duration = Duration::from_secs(5);
	for drain in [Duration::from_secs(6), Duration::from_secs(3600)] {
		let mut config = Config::default();
		config.goaway_mut().handover = HANDOVER;
		let mut rig = Rig::healthy_deadline(config, true).await;
		rig.drain(drain);
		let drained = kio::clock::now();
		rig.expect(&["migrating", "dial"]).await;
		kio::clock::sleep(SLOW).await;
		rig.connect().await;
		rig.expect(&["established"]).await;
		let window = kio::clock::now().saturating_add(HANDOVER);
		let ends = window.min(drained.saturating_add(drain));
		assert_eq!(rig.machine.predecessor().unwrap().1, ends);
		rig.expect(&["retired"]).await;
		assert_eq!(kio::clock::now(), ends);
		assert!(rig.machine.session().is_some(), "the replacement serves");
	}
}

/// Under [`Restart::Handoff`] a healthy session's empty-URI GOAWAY redials the same address once,
/// at once, while the drained session serves, so a replacement already serving beside the
/// draining process takes over. A redial that reaches the draining process again changes nothing
/// while the peer keeps it, and its close then reconnects like any drop.
#[kio::test]
async fn a_handoff_restart_redials_once_until_the_session_closes() {
	for drained in [false, true] {
		let mut config = config(INITIAL, Some(Duration::from_secs(1)));
		*config.restart_mut() = Restart::Handoff;
		let mut rig = Rig::healthy(config, false).await;
		let goaway = kio::clock::now();
		rig.goaway("");
		rig.expect(&["migrating", "dial"]).await;
		assert_eq!(kio::clock::now(), goaway, "the redial waited");
		rig.connect().await;
		if drained {
			rig.goaway("");
		}
		rig.expect(&["established", "retired"]).await;
		rig.rests().await;
		assert!(rig.machine.session().is_some(), "the replacement serves");
		rig.servers[1].abort(Error::Session(crate::SessionError::GoawayTimeout));
		rig.expect(&["offline", "dial"]).await;
	}
}

/// A session on a fallback probes the preferred transport and, once a probe gets through,
/// moves to it make-before-break: the fallback session sends a GOAWAY and drains as the
/// predecessor while the probe finishes its handshake, closes as soon as the replacement
/// serves and it carries nothing, and nothing goes offline in between.
#[kio::test]
async fn a_fallback_session_moves_to_the_preferred_transport() {
	let started = kio::clock::now();
	let mut rig = Rig::fallback(Config::default()).await;
	let first = probe(&mut rig.machine).await;
	let waited = first - started;
	assert!(
		waited >= PROBE_INITIAL / 2 && waited <= PROBE_INITIAL,
		"the first probe waited {waited:?}"
	);
	// The preferred transport is still out, so the fallback keeps serving.
	assert!(!rig.machine.probed(kio::clock::now(), Err(TestError::Dial)));
	assert!(rig.machine.predecessor().is_none());

	let second = probe(&mut rig.machine).await;
	assert!(second - first >= PROBE_INITIAL, "the wait never doubled");
	assert!(rig.machine.probed(kio::clock::now(), Ok(())));
	rig.expect(&["migrating"]).await;
	assert!(
		rig.machine.predecessor().is_some(),
		"the fallback session must drain rather than drop"
	);
	assert!(!is_closed(&rig.clients[0]));
	// The fallback's peer learns it is moving.
	kio::clock::sim::idle().await;
	assert!(matches!(
		rig.servers[0].draining().poll(&kio::Waiter::noop()),
		Poll::Ready(Ok(_))
	));
	rig.connect().await;

	// Idle, so the predecessor closes once the preferred session serves.
	rig.expect(&["established", "retired"]).await;
	assert!(is_closed(&rig.clients[0]) && !is_closed(&rig.clients[1]));
	assert!(rig.machine.predecessor().is_none());
	assert_eq!(rig.waits(), None, "off the fallback, nothing probes anymore");
}

/// A peer GOAWAY that arrives with a successful probe wins: the probe is dropped, and the
/// policy follows the peer's redirect rather than a move of its own.
#[kio::test]
async fn a_peer_goaway_wins_over_a_probe() {
	let mut rig = Rig::fallback(Config::default()).await;
	probe(&mut rig.machine).await;
	rig.goaway("");
	kio::clock::sim::idle().await;
	assert!(
		!rig.machine.probed(kio::clock::now(), Ok(())),
		"the probe hid the peer's GOAWAY"
	);
	rig.expect(&["migrating"]).await;
}

/// Once a probe got through, the fallback session drains as the predecessor, and a redirect its
/// peer sends while the handshake runs, or during the backoff after it failed, still decides
/// where we go: a handshake to the leaving node is dropped and the dial goes where it named.
#[kio::test]
async fn a_redirect_after_a_probe_got_through_is_followed() {
	for failed in [false, true] {
		let mut rig = Rig::fallback(Config::default()).await;
		probe(&mut rig.machine).await;
		assert!(rig.machine.probed(kio::clock::now(), Ok(())));
		rig.expect(&["migrating"]).await;
		if failed {
			rig.machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
			rig.expect(&["retrying"]).await;
		}
		rig.goaway("https://peer:2/");
		if !failed {
			rig.expect(&["abandon"]).await;
		}
		assert_eq!(dial(&mut rig.machine).await.target, url("https://peer:2/"));
		assert!(
			rig.machine.predecessor().is_some(),
			"the redirected session still drains"
		);
	}
}

/// A target that never reaches the preferred transport keeps its fallback session and
/// probes no faster than the doubling backoff allows, capped at one every five minutes.
#[kio::test]
async fn a_target_without_the_preferred_transport_probes_no_faster_than_the_bound() {
	let mut rig = Rig::fallback(Config::default()).await;
	let mut last = probe(&mut rig.machine).await;
	let mut delay = PROBE_INITIAL;
	for _ in 0..8 {
		assert!(!rig.machine.probed(kio::clock::now(), Err(TestError::Dial)));
		delay = (delay * 2).min(PROBE_MAX);
		let at = probe(&mut rig.machine).await;
		let gap = at - last;
		assert!(
			gap >= delay / 2 && gap <= delay,
			"a probe waited {gap:?}, outside the jittered {delay:?}"
		);
		last = at;
	}
	assert_eq!(delay, PROBE_MAX, "the backoff never reached its cap");
	assert!(rig.machine.session().is_some(), "the fallback must keep serving");
}

/// A probe that outlasts the connect timeout is abandoned and counts as a failed one, and the
/// fallback session ending stops the probing: the redial that follows races afresh.
#[kio::test]
async fn a_probe_ends_at_the_connect_timeout_or_with_its_session() {
	let config = Config {
		timeout: Some(Duration::from_secs(3)),
		..config(INITIAL, None)
	};
	let mut rig = Rig::fallback(config).await;
	let asked = probe(&mut rig.machine).await;
	rig.expect(&["abandon"]).await;
	assert_eq!(kio::clock::now() - asked, Duration::from_secs(3));
	// A late answer from the abandoned probe changes nothing.
	assert!(!rig.machine.probed(kio::clock::now(), Ok(())));
	let again = probe(&mut rig.machine).await;
	assert!(again - asked >= PROBE_INITIAL, "the abandoned probe never backed off");

	drop(rig.servers.pop());
	rig.expect(&["offline"]).await;
	assert!(
		!rig.machine.probed(kio::clock::now(), Ok(())),
		"a probe outlived its session"
	);
	rig.expect(&["dial"]).await;
}

/// Connecting once never probes or hands over: moving to another session is a second one.
#[kio::test]
async fn connecting_once_never_moves() {
	let config = Config {
		mode: Mode::Once,
		..Default::default()
	};
	let mut rig = Rig::fallback(config).await;
	kio::clock::sleep(PROBE_MAX * 2).await;
	assert_eq!(rig.waits(), None, "probed");
	rig.machine.handover();
	rig.machine.redial();
	rig.rests().await;
}

/// A session on a fallback stays there while the session before it drains, since leaving would
/// cut that one's readers short, then probes as usual.
#[kio::test]
async fn a_probe_waits_for_a_draining_predecessor() {
	let mut config = Config::default();
	config.goaway_mut().handover = Duration::from_secs(60);
	let mut rig = Rig::healthy(config, true).await;
	rig.goaway("");
	let left = kio::clock::now();
	rig.expect(&["migrating", "dial"]).await;
	rig.connect().await;
	rig.machine.fallback(kio::clock::now());
	rig.expect(&["established", "retired"]).await;
	assert!(
		left.elapsed() >= config.goaway().handover,
		"the predecessor was cut short"
	);
	rig.expect(&["probe"]).await;
}

/// A replacement that closes while the predecessor still carries a subscription hands serving
/// back to it as [`Action::Migrating`], never [`Action::Offline`]. Its window, which the closed
/// replacement started, stops until another is established, however late the policy polls and
/// whichever side drained it.
#[kio::test]
async fn a_closed_replacement_hands_back_to_the_serving_predecessor() {
	for ours in [false, true] {
		let config = config(INITIAL, None);
		let handover = config.goaway().handover;
		let mut rig = Rig::healthy(config, true).await;
		match ours {
			true => rig.machine.handover(),
			false => rig.goaway(""),
		}
		rig.expect(&["migrating", "dial"]).await;
		rig.connect().await;
		rig.expect(&["established"]).await;
		rig.close().await;
		kio::clock::sleep(handover * 2).await;
		let action = rig.expect(&["migrating", "retrying"]).await;
		assert!(matches!(action, Action::Retrying(TestError::Net(_))), "{action:?}");
		assert!(rig.machine.session().is_none(), "the replacement is gone");
		let (predecessor, _) = rig.machine.predecessor().expect("the predecessor still drains");
		assert!(
			predecessor.poll_idle(&kio::Waiter::noop()).is_pending(),
			"it still serves"
		);
		rig.expect(&["dial"]).await;
		kio::clock::sleep(handover * 2).await;
		rig.waits();
		assert!(!is_closed(&rig.clients[0]), "the only serving session was retired");
		rig.connect().await;
		rig.expect(&["established"]).await;
		let established = kio::clock::now();
		rig.expect(&["retired"]).await;
		assert_eq!(kio::clock::now(), established.saturating_add(handover));
	}
}

/// An idle predecessor closes only over an open replacement. One that closes first reads as
/// synced, its snapshots released, but the predecessor serves again; one that closes after leaves
/// nothing serving, which is reported once the predecessor retires.
#[kio::test]
async fn an_idle_predecessor_closes_only_over_an_open_replacement() {
	for closed_first in [true, false] {
		let mut rig = Rig::healthy(Config::default(), false).await;
		rig.goaway("");
		rig.expect(&["migrating", "dial"]).await;
		rig.connect().await;
		rig.expect(&["established"]).await;
		if closed_first {
			rig.close().await;
			rig.expect(&["migrating"]).await;
			assert!(
				rig.machine.predecessor().is_some(),
				"the predecessor closed over a closed replacement"
			);
			continue;
		}
		let (_, deadline) = rig.machine.predecessor().expect("the predecessor drains");
		// A poll while the replacement serves, synced, starts the idle predecessor's close.
		rig.waits();
		rig.clients[0].closed().await;
		rig.clients[1].abort(Error::Stream(crate::StreamError::Cancel));
		rig.expect(&["retired"]).await;
		// The graceful close ended it well before its handover would.
		assert!(kio::clock::now() < deadline);
		let action = rig.expect(&["offline"]).await;
		assert!(matches!(action, Action::Offline(Some(_))), "{action:?}");
		rig.expect(&["dial"]).await;
	}
}

/// A predecessor still carrying a reader its successor cannot take serves it until the
/// handover ends, counted from the successor's establishment, and a handover asked for
/// meanwhile waits for it, so one successor is dialed at a time.
#[kio::test]
async fn a_busy_predecessor_serves_until_the_cap_and_holds_the_next_handover() {
	let config = Config::default();
	let mut rig = Rig::healthy(config, true).await;
	rig.machine.handover();
	rig.expect(&["migrating", "dial"]).await;
	// The successor's peer serves nothing, so the reader stays on the predecessor.
	rig.connect().await;
	rig.expect(&["established"]).await;
	let ends = kio::clock::now().saturating_add(config.goaway().handover);
	assert_eq!(rig.machine.predecessor().unwrap().1, ends);

	kio::clock::sleep(Duration::from_secs(2)).await;
	rig.machine.handover();
	rig.expect(&["retired"]).await;
	assert_eq!(kio::clock::now(), ends);
	rig.clients[0].closed().await;
	// The held handover follows at once.
	rig.expect(&["migrating", "dial"]).await;
	assert_eq!(kio::clock::now(), ends);
}

/// Calls during a dial coalesce into one handover once its session is established, and a
/// session younger than the healthy bar is handed over only after the backoff's delay, which
/// escalates while sessions stay young and resets once one is healthy.
#[kio::test]
async fn handovers_coalesce_and_are_paced() {
	let mut rig = Rig::new(config(INITIAL, None));
	rig.expect(&["dial"]).await;
	let mut delay = INITIAL;
	for young in 0..4 {
		rig.machine.handover();
		rig.machine.handover();
		rig.connect().await;
		// Once the idle predecessor this session replaced has gone, the calls hand over once.
		match young {
			0 => rig.expect(&["established", "migrating"]).await,
			_ => rig.expect(&["established", "retired", "migrating"]).await,
		};
		let left = kio::clock::now();
		// Young, so the successor's dial waits out the backoff, the predecessor serving meanwhile.
		rig.expect(&["dial"]).await;
		let waited = kio::clock::now() - left;
		assert!(
			waited >= delay / 4 && waited <= delay,
			"waited {waited:?}, outside the jittered {delay:?}"
		);
		delay = (delay * 2).min(MAX);
	}

	for _ in 0..2 {
		rig.connect().await;
		rig.expect(&["established", "retired"]).await;
		kio::clock::sleep(Duration::from_secs(2)).await;
		rig.machine.handover();
		let asked = kio::clock::now();
		rig.expect(&["migrating", "dial"]).await;
		assert_eq!(kio::clock::now(), asked, "a healthy session waited to hand over");
	}
	rig.connect().await;
	rig.expect(&["established", "retired"]).await;
	rig.rests().await;
}

/// The next dial takes the latest tokens anyway, so it meets a handover asked for with neither a
/// session nor a dial, or during a dial that then fails: the session it establishes stays.
#[kio::test]
async fn a_handover_is_met_by_the_next_dial() {
	let mut rig = Rig::new(config(INITIAL, None));
	for during in ["idle", "backoff", "failed dial"] {
		if during != "idle" {
			drop(rig.servers.pop());
			rig.expect(&["offline"]).await;
		}
		match during {
			"failed dial" => {
				rig.expect(&["dial"]).await;
				rig.machine.handover();
				rig.machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
				rig.expect(&["retrying"]).await;
			}
			_ => rig.machine.handover(),
		}
		rig.expect(&["dial"]).await;
		rig.connect().await;
		rig.expect(&["established"]).await;
		rig.rests().await;
	}
}

/// A handover presents fresh tokens through [`Dials`], and its successor's failed dials retry
/// on the backoff while the predecessor serves with no deadline, until one connects.
#[kio::test]
async fn a_handover_signs_its_successor_and_retries_while_the_predecessor_serves() {
	let (dials, failures) = answered(|_| Reply::Sign);
	let mut rig = Rig::over(policy(config(INITIAL, None), &["tcp://peer:1/"]).with_dials(dials));
	assert_eq!(dial(&mut rig.machine).await.token.as_deref(), Some("sig-1"));
	rig.connect().await;
	rig.expect(&["established"]).await;
	kio::clock::sleep(Duration::from_secs(2)).await;
	rig.machine.handover();
	rig.expect(&["migrating"]).await;
	let attempt = dial(&mut rig.machine).await;
	assert_eq!(
		attempt.token.as_deref(),
		Some("sig-2"),
		"the successor reused the old tokens"
	);
	for _ in 0..4 {
		rig.machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
		rig.expect(&["retrying", "dial"]).await;
	}
	assert!(rig.machine.predecessor().is_some(), "the predecessor still serves");
	assert!(!is_closed(&rig.clients[0]));
	assert_eq!(failures.lock().unwrap().len(), 6);
}

/// The policy must not log or report a credential riding in a dial URL.
///
/// A LAN mesh's membership proof rides as a URL path segment, since raw QUIC has no
/// headers to put it in, and a dial URL logged verbatim would hand a replayable credential
/// to anyone who can read logs. This drives the real `tracing` events rather than the
/// formatter alone, so it also catches a log site that forgot to use it.
#[test]
fn dialing_never_logs_the_credential() {
	const SECRET: &str = "b91d7fe20c4a";
	let targets = vec![
		url(&format!(
			"moqt://user:{SECRET}@a.example/.cluster/{SECRET}?jwt={SECRET}"
		)),
		url(&format!("moqt://b.example/.cluster/{SECRET}")),
	];
	let started = Instant::now();
	let mut machine =
		Reconnect::<Url, TestError>::new(Config::default(), targets, auth::Tokens::new(Vec::new()), started).unwrap();
	let waiter = kio::Waiter::noop();

	let mut reported = Vec::new();
	let events = crate::test_tracing::capture(tracing::Level::DEBUG, || {
		assert!(matches!(machine.poll(started, &waiter), Action::Dial(_)));
		// The first address has a fallback, so it times out with an error naming it.
		let expired = started.saturating_add(ATTEMPT);
		assert!(matches!(machine.poll(expired, &waiter), Action::Abandon));
		assert!(matches!(machine.poll(expired, &waiter), Action::Dial(_)));
		machine.failed(expired, TestError::Dial, Verdict::Retry);
		match machine.poll(expired, &waiter) {
			Action::Done(Err(err)) => reported.push(err.to_string()),
			action => panic!("unexpected {action:?}"),
		}
	});

	// The log lines did happen, so the assertion below isn't vacuously true.
	assert!(events.iter().any(|event| event.contains("connecting")), "{events:?}");
	assert!(events.iter().any(|event| event.contains("a.example")), "{events:?}");
	for line in events.iter().chain(&reported) {
		assert!(!line.contains(SECRET), "leaked the credential: {line}");
	}
}

#[test]
fn invalid_configs_are_refused() {
	assert!(matches!(
		Machine::new(
			Config::default(),
			Vec::new(),
			auth::Tokens::new(Vec::new()),
			Instant::now()
		),
		Err(ConfigError::Empty)
	));
	let config = Config {
		healthy: Duration::ZERO,
		..Default::default()
	};
	assert!(matches!(
		Machine::new(
			config,
			vec![url("tcp://peer:1/")],
			auth::Tokens::new(Vec::new()),
			Instant::now()
		),
		Err(ConfigError::Healthy)
	));
}

/// The delay doubles up to the cap and stays there, and each knob turns off one way: no wait, no
/// cap, no growth. None of them touches the healthy bar, which is what keeps an immediate close a
/// failed attempt.
#[test]
fn each_pacing_knob_turns_off() {
	let ms = Duration::from_millis;
	let defaults = Backoff {
		initial: ms(100),
		multiplier: 2,
		max: Some(ms(400)),
		..Default::default()
	};
	for (knob, backoff, delays) in [
		("none", defaults, [100, 200, 400, 400, 400]),
		(
			"initial",
			Backoff {
				initial: Duration::ZERO,
				..defaults
			},
			[0; 5],
		),
		("max", Backoff { max: None, ..defaults }, [100, 200, 400, 800, 1600]),
		// Zero is a real cap, not "uncapped": every redial goes at once.
		(
			"zero max",
			Backoff {
				max: Some(Duration::ZERO),
				..defaults
			},
			[0; 5],
		),
		// A cap below the first delay caps it too.
		(
			"low max",
			Backoff {
				max: Some(ms(50)),
				..defaults
			},
			[50; 5],
		),
		(
			"multiplier",
			Backoff {
				multiplier: 0,
				..defaults
			},
			[100; 5],
		),
	] {
		let pacing = Pacing::new(&backoff, Config::default().healthy);
		let paced: Vec<_> = std::iter::successors(Some(pacing.initial), |delay| Some(pacing.next(*delay)))
			.take(5)
			.collect();
		assert_eq!(paced, delays.map(ms), "{knob}");
		assert_eq!(pacing.healthy, Config::default().healthy, "{knob}");
	}
	assert_eq!(Pacing::new(&defaults, Config::default().healthy).settled(), ms(400));
	let uncapped = Backoff { max: None, ..defaults };
	assert_eq!(
		Pacing::new(&uncapped, Config::default().healthy).settled(),
		Config::default().healthy
	);
}

/// What [`answered`] does with one dial, given how many came before it.
enum Reply {
	/// Present `sig-<n>`, counting dials from 1.
	Sign,
	/// Fail it, which ends the policy.
	Fail,
	/// Hold it unanswered, as a stuck signer would.
	Hold,
	/// Drop it unanswered.
	Drop,
}

type Failures = Arc<Mutex<Vec<Option<String>>>>;

/// Dials each answered by `reply`, recording every dial's failure, until the policy ends.
fn answered(reply: impl FnMut(usize) -> Reply + Send + 'static) -> (Dials<TestError>, Failures) {
	let dials = Dials::new();
	let failures = answer(&dials, reply);
	(dials, failures)
}

fn answer(dials: &Dials<TestError>, mut reply: impl FnMut(usize) -> Reply + Send + 'static) -> Failures {
	let failures = Failures::default();
	let (dials, record) = (dials.clone(), failures.clone());
	drop(kio::clock::sim::spawn(async move {
		let mut held = Vec::new();
		while let Some(dial) = dials.next().await {
			let n = {
				let mut record = record.lock().unwrap();
				record.push(dial.failure().map(ToString::to_string));
				record.len()
			};
			match reply(n) {
				Reply::Sign => dial.present(vec![format!("sig-{n}").parse().unwrap()]),
				Reply::Fail => dial.fail(TestError::GaveUp),
				Reply::Hold => held.push(dial),
				Reply::Drop => drop(dial),
			}
		}
	}));
	failures
}

/// The tokens of dials 1 through `n`, as [`Reply::Sign`] presents them.
fn signatures(n: usize) -> Vec<Option<String>> {
	(1..=n).map(|n| Some(format!("sig-{n}"))).collect()
}

/// Dials fail fast like fixed tokens until a session is established: a peer never reached, or
/// one that refuses the first session, ends the policy with that error and closes the queue.
#[kio::test]
async fn dials_fail_fast_until_established() {
	for refused in [
		Peer::Fail(Verdict::Retry),
		Peer::Refuse(crate::SessionError::Unauthorized),
	] {
		let (dials, failures) = answered(|_| Reply::Sign);
		let mut machine = policy(config(INITIAL, None), &["tcp://peer:1/"]).with_dials(dials.clone());
		let (ended, run) = finish(&mut machine, &[("tcp://peer:1/", refused)]).await;
		assert!(matches!(ended, Err(TestError::Dial | TestError::Net(_))), "{ended:?}");
		assert_eq!(run.tokens, signatures(1));
		assert_eq!(*failures.lock().unwrap(), [None]);
		assert!(dials.next().await.is_none(), "the ended policy left its queue open");
	}
}

/// Once established, dials retry a peer no longer reached on the backoff: each dial carries
/// its own answer and the last one's failure, until the caller fails one.
#[kio::test]
async fn established_dials_retry_until_one_fails() {
	let (dials, failures) = answered(|n| if n < 4 { Reply::Sign } else { Reply::Fail });
	let started = kio::clock::now();
	let mut machine = established(policy(config(INITIAL, None), &["tcp://peer:1/"]).with_dials(dials));
	let (ended, run) = finish(&mut machine, &[("tcp://peer:1/", Peer::Fail(Verdict::Retry))]).await;
	assert!(matches!(ended, Err(TestError::GaveUp)), "{ended:?}");
	assert_eq!(run.tokens, signatures(3));
	let failed = Some("dial failed".to_string());
	assert_eq!(
		*failures.lock().unwrap(),
		[None, failed.clone(), failed.clone(), failed]
	);
	assert_eq!(run.events, ["retrying"; 3]);
	assert!(
		kio::clock::now() - started >= INITIAL / 4 + INITIAL / 2,
		"retried without backing off"
	);
}

/// Once established, a session closed before acceptance, a refused credential, is retried
/// with the refusal on the next dial; a session established again clears it, so a GOAWAY's
/// handover reports none.
#[kio::test]
async fn established_dials_report_a_refusal_on_the_next_dial() {
	let (dials, failures) = answered(|_| Reply::Sign);
	let mut machine = established(policy(config(INITIAL, None), &["tcp://peer:1/"]).with_dials(dials));
	let mut run = accept(&mut machine, &[("tcp://peer:1/", Peer::Withhold)], 1).await;
	run.refuse();
	let peers = [("tcp://peer:1/", Peer::Serve)];
	drive(&mut machine, &peers, &mut run, |run| {
		run.events.contains(&"established")
	})
	.await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	drive(&mut machine, &peers, &mut run, |run| run.accepts.len() == 3).await;

	let reported: Vec<_> = failures.lock().unwrap().iter().map(Option::is_some).collect();
	assert_eq!(reported, [false, true, false], "only the refusal is reported, once");
	assert_eq!(run.tokens, signatures(3));
}

/// Dials serve one policy: another given them ends at once, leaving them to the first, and dials
/// a policy replaced end as if it had, so their answerer stops.
#[kio::test]
async fn dials_serve_one_policy() {
	let dials = Dials::new();
	let mut first = policy(config(INITIAL, None), &["tcp://peer:1/"]).with_dials(dials.clone());
	let mut second = policy(config(INITIAL, None), &["tcp://peer:1/"]).with_dials(dials.clone());
	let (ended, _) = finish(&mut second, &[]).await;
	assert!(matches!(ended, Err(TestError::Policy(Failure::Taken))), "{ended:?}");
	drop(second);

	answer(&dials, |_| Reply::Sign);
	let run = accept(&mut first, &[("tcp://peer:1/", Peer::Serve)], 1).await;
	assert_eq!(run.tokens, signatures(1));

	let _replacing = first.with_dials(Dials::new());
	assert!(dials.next().await.is_none());
}

/// Once established, a dial left unanswered spends the connect timeout, failing as a slow dial
/// does, and the next dial reports it; one dropped unanswered ends the policy.
#[kio::test]
async fn an_unanswered_dial_times_out_and_a_dropped_one_ends_the_policy() {
	const TIMEOUT: Duration = Duration::from_secs(1);
	let (dials, failures) = answered(|n| match n {
		1 => Reply::Hold,
		2 => Reply::Sign,
		_ => Reply::Drop,
	});
	let mut config = config(INITIAL, None);
	config.timeout = Some(TIMEOUT);
	let started = kio::clock::now();
	let mut machine = established(policy(config, &["tcp://peer:1/"]).with_dials(dials));
	let peers = [("tcp://peer:1/", Peer::Close)];
	let run = accept(&mut machine, &peers, 1).await;
	assert!(
		kio::clock::now() - started >= TIMEOUT,
		"the held dial did not spend the timeout"
	);
	assert_eq!(run.tokens, [Some("sig-2".into())]);
	let (ended, _) = finish(&mut machine, &peers).await;
	assert!(
		matches!(ended, Err(TestError::Policy(Failure::Unanswered))),
		"{ended:?}"
	);
	let timeout = Failure::Timeout(TIMEOUT).to_string();
	assert_eq!(failures.lock().unwrap()[1], Some(timeout));
}

/// A dial a signer answered presents its proof once, in SETUP: its moq-transport requests
/// carry no token, so a decider admitting a proof once never sees it again. A held token rides
/// the requests instead.
#[kio::test]
async fn a_signed_dial_carries_no_token_on_its_requests() {
	for (signed, peer) in [(true, "tcp://peer:1/"), (false, "tcp://peer:1/")] {
		let mut machine = policy(config(INITIAL, None), &[peer]);
		let mut machine = match signed {
			true => machine.with_dials(answered(|_| Reply::Sign).0),
			false => {
				machine.core.io.tokens = Some(auth::Tokens::new(vec!["held".parse().unwrap()]));
				machine
			}
		};
		let tokens = machine.core.io.tokens.clone().expect("tokens");
		let client = dial(&mut machine).await.client(&crate::Client::new());
		let link = Link {
			version: "moq-transport-18".parse().unwrap(),
			..Default::default()
		};
		let (session, _server, _) = pair(client, crate::Server::new(), link).await;
		let carried = || session.tokens().carried(&mut 0).map(|token| token.value);
		let held = |token: &str| (!signed).then(|| token.as_bytes().to_vec());
		assert_eq!(carried(), held("held"), "{peer}: signed={signed}");
		tokens.set(vec!["changed".parse().unwrap()]);
		assert_eq!(carried(), held("changed"), "{peer}: signed={signed}, after a change");
	}
}

/// A direct policy dials its one URL as it is given, with neither tokens nor signers, and on a
/// GOAWAY redials it whatever the peer names, never probing off a fallback.
#[kio::test]
async fn a_direct_policy_ignores_credentials_redirects_and_fallbacks() {
	let dials = Dials::<TestError>::new();
	let targets = vec![url("tcp://peer:1/")];
	let machine = Reconnect::direct(Config::default(), targets.clone(), kio::clock::now()).unwrap();
	let machine = machine.with_dials(dials.clone());
	assert!(dials.claim(), "the direct policy claimed the dials");
	let mut rig = Rig::over(machine);
	assert!(dial(&mut rig.machine).await.auth.is_none());
	rig.connect().await;
	rig.machine.fallback(kio::clock::now());
	rig.expect(&["established"]).await;
	assert_eq!(rig.waits(), None, "probes a fallback");
	rig.goaway("https://other.example/");
	rig.expect(&["migrating"]).await;
	assert_eq!(dial(&mut rig.machine).await.target, targets[0]);
}

/// A policy told to retry from startup does, over URLs too, within a window that a session its
/// peer never answered cannot renew.
#[kio::test]
async fn retrying_from_startup_keeps_its_window() {
	let mut machine = policy(Config::default(), &["https://peer/"]).with_retry_from_startup(true);
	dial(&mut machine).await;
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	expect(&mut machine, &["retrying", "dial"]).await;

	let window = Config::default().healthy;
	let mut policy = Reconnect::<_, TestError>::direct(config(INITIAL, Some(window)), vec![()], kio::clock::now())
		.unwrap()
		.with_retry_from_startup(true);
	dial(&mut policy).await;
	let link = Link {
		withhold: true,
		..Default::default()
	};
	let (client, server, _requests) = pair(crate::Client::new(), crate::Server::new(), link).await;
	policy.connected(kio::clock::now(), client);
	kio::clock::sleep(window * 2).await;
	server.abort(Error::Closed);
	let action = expect(&mut policy, &["offline"]).await;
	assert!(matches!(action, Action::Offline(Some(_))));
	expect(&mut policy, &["done"]).await;
}

#[kio::test]
async fn signing_disables_set_with_constructor_tokens() {
	let set = auth::Tokens::new(Vec::new());
	let machine = policy_tokens(config(INITIAL, None), &["tcp://peer:1/"], set.clone());
	let dials = Dials::new();
	let _policy = machine.with_dials(dials);
	set.set(vec!["ignored".parse().unwrap()]);
	assert!(matches!(set.poll_answered(&kio::Waiter::noop()), Poll::Ready(Ok(()))));
}

/// A client and server feeding `subscriber` from what `publisher` serves, over a slow link. Every
/// client session names the same peer node, as each session of one `moq_tokio::Connection` does.
/// The server reads with `uplink`, and the client otherwise.
fn feeding(
	subscriber: &crate::origin::Producer,
	publisher: &crate::origin::Producer,
	uplink: bool,
) -> (crate::Client, crate::Server, Link) {
	let dial = crate::Client::new().with_peer_node(crate::NodeId::TEST_PEER);
	let serve = crate::Server::new();
	let link = Link {
		latency: Duration::from_millis(50),
		..Default::default()
	};
	match uplink {
		true => (
			dial.with_publisher(publisher.consume()),
			serve.with_subscriber(subscriber.clone()),
			link,
		),
		false => (
			dial.with_subscriber(subscriber.clone()),
			serve.with_publisher(publisher.consume()),
			link,
		),
	}
}

/// A subscription through a session that leaves, by [`Reconnect::handover`] or for the preferred
/// transport, reads every frame of a live track across the move under the default budget, from the
/// first group that reached it before the next one did, whichever end publishes it and
/// however long the successor's handshake takes: the predecessor serves with no deadline until
/// the successor is established, the reader moves to the successor's route at a group boundary,
/// and the predecessor, idle then, closes long before its handover ends instead of being aborted
/// at it with `GoawayTimeout`.
#[kio::test]
async fn a_live_subscription_carries_across_a_handover() {
	for (fallback, uplink) in [(false, false), (false, true), (true, false), (true, true)] {
		let (publisher, _route, track) = feed();
		let subscriber = origin(2);
		let config = Config::default();
		let mut rig = Rig::new(config);
		rig.expect(&["dial"]).await;
		let (dial, serve, link) = feeding(&subscriber, &publisher, uplink);
		let (client, server, _) = pair(dial, serve, link).await;
		rig.connected(client, server);
		rig.expect(&["established"]).await;

		// A group every 100 ms until stopped, each of one frame numbering it.
		let (written, stopped) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
		let (count, stop) = (written.clone(), stopped.clone());
		drop(kio::clock::sim::spawn(async move {
			while !stop.load(Relaxed) {
				let n = count.fetch_add(1, Relaxed);
				let at = crate::Timestamp::from_millis(n).unwrap();
				let group = track.append_group(Frame::new(at, n.to_string().into_bytes())).unwrap();
				group.finish().unwrap();
				kio::clock::sleep(Duration::from_millis(100)).await;
			}
			// Held open, so its reader sees no end.
			std::future::pending::<()>().await;
			drop(track);
		}));
		let mut sub = subscribe(&subscriber).await;
		let frames = Arc::new(Mutex::new(Vec::new()));
		let read = frames.clone();
		drop(kio::clock::sim::spawn(async move {
			let read_all = async {
				while let Some(mut group) = sub.recv_group().await? {
					match group.read_frame().await {
						// Its budget gave up on a group still in flight as the next landed.
						Err(Error::Stream(crate::StreamError::Old)) => continue,
						frame => {
							let frame = frame?.expect("each group holds a frame");
							let n: u64 = String::from_utf8_lossy(&frame.payload).parse().unwrap();
							read.lock().unwrap().push(Ok(n));
						}
					}
					// One read whole ended, whatever becomes of the copy a move reads on from.
					assert!(group.read_frame().await?.is_none());
				}
				Ok(())
			};
			// Kept, since the sessions this rig drops once checked end the reader too.
			if let Err(err) = read_all.await {
				read.lock().unwrap().push(Err::<_, Error>(err));
			}
		}));

		if fallback {
			rig.machine.fallback(kio::clock::now());
			probe(&mut rig.machine).await;
			assert!(rig.machine.probed(kio::clock::now(), Ok(())));
			rig.expect(&["migrating"]).await;
		} else {
			kio::clock::sleep(Duration::from_secs(2)).await;
			rig.machine.handover();
			rig.expect(&["migrating", "dial"]).await;
		}
		// A handshake slower than the whole handover, as QUIC on a loaded host.
		kio::clock::sleep(config.goaway().handover + Duration::from_secs(2)).await;
		rig.waits();
		assert!(
			rig.machine.predecessor().is_some(),
			"gave up on a successor still connecting"
		);
		assert!(!is_closed(&rig.clients[0]));
		let (dial, serve, link) = feeding(&subscriber, &publisher, uplink);
		let (client, server, _) = pair(dial, serve, link).await;
		rig.connected(client, server);
		rig.expect(&["established"]).await;
		let established = kio::clock::now();
		rig.expect(&["retired"]).await;
		assert!(
			kio::clock::now() < established.saturating_add(config.goaway().handover),
			"the predecessor held its reader until the handover ended"
		);
		assert!(is_closed(&rig.clients[0]) && !is_closed(&rig.clients[1]));

		// The reader carries on over the successor alone.
		kio::clock::sleep(Duration::from_secs(1)).await;
		stopped.store(true, Relaxed);
		let written = written.load(Relaxed);
		// The last group's delivery, which the sessions' own timers never let the runtime idle for.
		kio::clock::sleep(Duration::from_millis(100)).await;
		let frames: Result<Vec<_>, _> = frames.lock().unwrap().iter().cloned().collect();
		let frames = frames.expect("the subscription failed");
		let first = *frames.first().expect("frames were read");
		assert_eq!(
			frames,
			(first..written).collect::<Vec<_>>(),
			"a frame was lost or repeated across the move: fallback={fallback} uplink={uplink}"
		);
	}
}

/// A grant to subscribe beneath `path` alone.
fn subscribing(path: &str) -> auth::Grant {
	let mut grant = auth::Grant::default();
	grant.subscribe = [crate::Prefix::try_from(path).unwrap()].into_iter().collect();
	grant
}

/// The idle predecessor closes only once its successor has synced what its peer announces, with
/// every token the peer has yet to answer holding it, so the successor's routes are in before the
/// predecessor's go and no broadcast reads as gone across a migration.
#[kio::test]
async fn a_predecessor_stays_until_its_successor_synced_every_token() {
	const TOKENS: [&str; 2] = ["room/a", "room/b"];
	for withhold in [false, true] {
		let publisher = origin(1);
		let _routes = ["room/a/cam", "room/b/cam"]
			.map(|path| publisher.route(path, crate::origin::RouteOptions::default()).unwrap());
		let subscriber = origin(2);
		// Watched, so each client session asks its peer about the scope, and read as each change
		// lands, so none is folded into a later one.
		let mut routes = subscriber.consume().routes();
		let events = Arc::new(Mutex::new(Vec::new()));
		let seen = events.clone();
		drop(kio::clock::sim::spawn(async move {
			while let Some(event) = routes.next().await {
				seen.lock()
					.unwrap()
					.push((event.announce.prefix.to_string(), event.kind));
			}
		}));
		let auth = auth::Handle::new();
		let _tokens = TOKENS.map(|token| auth.add(token.as_bytes()).unwrap());
		// Connect a session whose peer grants the connection nothing and each token its path,
		// returning the request for `room/b` instead with `withhold`.
		let link = async |rig: &mut Rig, withhold: bool| {
			let (dial, serve, link) = feeding(&subscriber, &publisher, false);
			let link = Link { withhold: true, ..link };
			let (client, server, requests) = pair(dial.with_auth(auth.clone()), serve, link).await;
			rig.connected(client, server);
			let mut requests = requests.unwrap();
			let mut held = None;
			for _ in 0..=TOKENS.len() {
				let request = kio::wait(|waiter| requests.poll_next(waiter)).await.unwrap();
				let token = String::from_utf8(request.token().to_vec()).unwrap();
				match token.as_str() {
					"" => rig.held.push(Box::new(request.accept(auth::Grant::default()))),
					"room/b" if withhold => held = Some(request),
					path => rig.held.push(Box::new(request.accept(subscribing(path)))),
				}
			}
			rig.held.push(Box::new(requests));
			held
		};

		let mut rig = Rig::new(Config::default());
		rig.expect(&["dial"]).await;
		link(&mut rig, false).await;
		rig.expect(&["established"]).await;
		kio::clock::sleep(Duration::from_secs(2)).await;
		assert_eq!(events.lock().unwrap().len(), 2, "{events:?}");

		rig.machine.handover();
		rig.expect(&["migrating", "dial"]).await;
		let held = link(&mut rig, withhold).await;
		rig.expect(&["established"]).await;
		assert_eq!(held.is_some(), withhold);
		if let Some(request) = held {
			for _ in 0..5 {
				kio::clock::sleep(Duration::from_secs(1)).await;
				rig.waits();
			}
			assert!(!is_closed(&rig.clients[0]));
			rig.held.push(Box::new(request.accept(subscribing("room/b"))));
		}
		let answered = kio::clock::now();
		rig.expect(&["retired"]).await;
		assert!(kio::clock::now() - answered < Duration::from_secs(1));

		kio::clock::sleep(Duration::from_secs(1)).await;
		let events = events.lock().unwrap().clone();
		assert!(
			!events
				.iter()
				.any(|(_, kind)| matches!(kind, crate::origin::RouteKind::End | crate::origin::RouteKind::Offline)),
			"a broadcast read as gone across the handover: {events:?}"
		);
	}
}
