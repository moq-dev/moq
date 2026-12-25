//! The policy driven over in-memory sessions on the simulated clock, so each timing is exact.

use super::*;
use crate::frame::Frame;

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

fn url(value: &str) -> Url {
	value.parse().expect("valid url")
}

/// What the peer at an address does with each dial.
#[derive(Clone)]
enum Peer {
	/// Accept, then drop the session at once.
	Close,
	/// Accept, then send a GOAWAY naming this URI (empty for a restart) and keep serving.
	Goaway(String),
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

fn version() -> crate::Version {
	"moq-lite-07".parse().unwrap()
}

/// Run an in-memory MoQ handshake, returning the client and server sessions.
async fn handshake() -> (Session, Session) {
	let (client, server, _) = handshake_with(version(), false).await;
	(client, server)
}

/// Run an in-memory MoQ handshake over `version`, returning the client and server sessions.
/// With `withhold`, the server answers the client's tokens itself and never does, returning
/// the queue that keeps them unanswered while it is held.
async fn handshake_with(version: crate::Version, withhold: bool) -> (Session, Session, Option<auth::Requests>) {
	handshake_client(crate::Client::new(), version, withhold).await
}

async fn handshake_client(
	dial: crate::Client,
	version: crate::Version,
	withhold: bool,
) -> (Session, Session, Option<auth::Requests>) {
	let (client, server) = crate::transport::memory::pair({
		let mut config = crate::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		config
	});
	let dial = dial.with_versions(version.into());
	let serve = crate::Server::new().with_versions(version.into());
	let (client, (server, requests)) = futures::join!(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let mut handshake = serve.handshake(kio::clock::now(), server).await.unwrap();
			let requests = withhold.then(|| handshake.requests());
			let (session, driver) = handshake.ok().await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			(session, requests)
		},
	);
	(client, server, requests)
}

/// The next action that is neither a wait nor [`Action::Established`], sleeping on the
/// simulated clock meanwhile.
async fn next<A: Clone, E: Clone + std::fmt::Display + From<Error> + From<Failure>>(
	machine: &mut Reconnect<A, E>,
) -> Action<A, E> {
	loop {
		match next_any(machine).await {
			Action::Established(_) => continue,
			action => return action,
		}
	}
}

/// The next action that is not a wait, sleeping on the simulated clock meanwhile.
async fn next_any<A: Clone, E: Clone + std::fmt::Display + From<Error> + From<Failure>>(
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

/// A record of one policy run.
#[derive(Default)]
struct Run {
	/// The URL and instant of each session that came up.
	accepts: Vec<(Url, Instant)>,
	/// The URL of every dial.
	dials: Vec<Url>,
	/// The connection credential each dial carried.
	tokens: Vec<Option<String>>,
	/// Every action other than a dial, a wait, or the end, by name.
	events: Vec<&'static str>,
	/// The server sides still serving.
	servers: Vec<Session>,
	/// The auth queues of the servers withholding their answer.
	withheld: Vec<auth::Requests>,
}

/// Drive `machine` against `peers` until it ends, or until `stop` says so.
async fn drive<A: Target>(
	machine: &mut Reconnect<A, TestError>,
	peers: &[(Url, Peer)],
	run: &mut Run,
	mut stop: impl FnMut(&Run) -> bool,
) -> Option<Result<(), TestError>> {
	while !stop(run) {
		let attempt = match next_any(machine).await {
			Action::Dial(attempt) => attempt,
			Action::Done(res) => return Some(res),
			Action::Established(_) => {
				run.events.push("established");
				continue;
			}
			Action::Abandon => {
				run.events.push("abandon");
				continue;
			}
			Action::Migrating => {
				run.events.push("migrating");
				continue;
			}
			Action::Retired => {
				run.events.push("retired");
				continue;
			}
			Action::Offline(_) => {
				run.events.push("offline");
				continue;
			}
			Action::Retrying(_) => {
				run.events.push("retrying");
				continue;
			}
			Action::Probe(_) => unreachable!("no test driven here reports a fallback"),
			Action::Wait(_) => unreachable!("next_any never returns a wait"),
		};
		let url = attempt.target().url().clone();
		run.dials.push(url.clone());
		run.tokens.push(attempt.token.clone());
		let (_, peer) = peers.iter().find(|(peer, _)| *peer == url).expect("an unknown peer");
		match peer {
			Peer::Hang => {}
			Peer::Fail(verdict) => machine.failed(kio::clock::now(), TestError::Dial, *verdict),
			Peer::Close | Peer::Goaway(_) | Peer::Serve | Peer::Withhold | Peer::Refuse(_) => {
				let withhold = matches!(peer, Peer::Withhold | Peer::Refuse(_));
				let (client, server, withheld) = handshake_with(version(), withhold).await;
				run.withheld.extend(withheld);
				run.accepts.push((url, kio::clock::now()));
				match peer {
					Peer::Close => drop(server),
					Peer::Refuse(code) => server.abort(code.clone().into()),
					Peer::Goaway(uri) => {
						let goaway = match uri.is_empty() {
							true => goaway::Goaway::new(),
							false => goaway::Goaway::redirect(uri.clone()),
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

fn config(initial: Duration, timeout: Option<Duration>) -> Config {
	let mut config = Config::default();
	config.backoff.initial = initial;
	config.backoff.max = Some(MAX);
	config.backoff.timeout = timeout;
	config
}

/// `machine` as it stands once a session has been established, so a failed walk retries.
fn established<A, E>(mut machine: Reconnect<A, E>) -> Reconnect<A, E> {
	machine.core.established = true;
	machine
}

/// Check each gap between consecutive sessions against the jittered delay it should
/// have waited: between a quarter of `delay` and all of it, starting at `initial` and
/// doubling up to `max`.
fn assert_paced(accepts: &[(Url, Instant)], initial: Duration, max: Duration) {
	let mut delay = initial;
	for (index, pair) in accepts.windows(2).enumerate() {
		let gap = pair[1].1 - pair[0].1;
		assert!(
			gap >= delay / 4 && gap <= delay,
			"retry {index} waited {gap:?}, outside the jittered {delay:?}"
		);
		delay = (delay * 2).min(max);
	}
}

/// A peer that accepts and then closes every session at once never earns the healthy
/// reset: the delay escalates to the cap, and the timeout ends the policy.
#[kio::test]
async fn an_immediate_close_loop_escalates_until_the_timeout() {
	const TIMEOUT: Duration = Duration::from_secs(2);
	let peer = url("tcp://peer:1/");
	let started = kio::clock::now();
	let mut machine = established(Reconnect::new(config(INITIAL, Some(TIMEOUT)), vec![peer.clone()], started).unwrap());
	let mut run = Run::default();

	let err = drive(&mut machine, &[(peer, Peer::Close)], &mut run, |_| false)
		.await
		.unwrap()
		.expect_err("a flapping peer kept the connection");
	assert!(
		matches!(err, TestError::Policy(Failure::Exhausted { last: Some(_), .. })),
		"{err}"
	);
	assert_eq!(
		kio::clock::now() - started,
		TIMEOUT,
		"the timeout did not end the policy"
	);
	assert!(run.accepts.len() >= 6, "only {} sessions", run.accepts.len());
	assert_paced(&run.accepts, INITIAL, MAX);
}

/// The default backoff is plain exponential: 200 ms, doubling after every failed attempt
/// (400 ms, 800 ms, 1.6 s, 3.2 s) up to the 5 s cap.
#[kio::test]
async fn the_default_backoff_doubles_from_200ms_to_the_cap() {
	let peer = url("tcp://peer:1/");
	let mut machine = established(Reconnect::new(Config::default(), vec![peer.clone()], kio::clock::now()).unwrap());
	let mut run = Run::default();

	let ended = drive(&mut machine, &[(peer, Peer::Close)], &mut run, |run| {
		run.accepts.len() == 8
	})
	.await;
	assert!(ended.is_none(), "the default backoff gave up");
	assert_paced(&run.accepts, Duration::from_millis(200), Duration::from_secs(5));
}

/// A peer restarting with an empty-URI GOAWAY on every session paces the redials like
/// failures, yet never spends the timeout: each drained session still served.
#[kio::test]
async fn an_immediate_restart_loop_escalates_without_giving_up() {
	const TIMEOUT: Duration = Duration::from_millis(500);
	let peer = url("tcp://peer:1/");
	let mut machine = Reconnect::new(config(INITIAL, Some(TIMEOUT)), vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();

	let ended = drive(&mut machine, &[(peer, Peer::Goaway(String::new()))], &mut run, |run| {
		run.accepts.len() == 10
	})
	.await;
	assert!(ended.is_none(), "a restarting peer ended the connection");
	assert!(
		run.accepts[9].1 - run.accepts[0].1 > TIMEOUT * 2,
		"the redials outran the backoff"
	);
	assert!(!run.events.contains(&"retrying"), "a restart is no failure");
	assert_paced(&run.accepts, INITIAL, MAX);
}

/// Two peers that redirect to each other the moment a session is up are failed attempts:
/// the delay escalates across both, and the timeout ends the policy.
#[kio::test]
async fn an_immediate_redirect_loop_escalates_until_the_timeout() {
	const TIMEOUT: Duration = Duration::from_secs(2);
	let a = url("tcp://peer:1/");
	let b = url("tcp://peer:2/");
	let peers = [
		(a.clone(), Peer::Goaway(b.to_string())),
		(b.clone(), Peer::Goaway(a.to_string())),
	];
	let started = kio::clock::now();
	let mut machine = Reconnect::new(config(INITIAL, Some(TIMEOUT)), vec![a.clone()], started).unwrap();
	let mut run = Run::default();

	let err = drive(&mut machine, &peers, &mut run, |_| false)
		.await
		.unwrap()
		.expect_err("a redirect loop kept the connection");
	assert!(err.to_string().contains("redirect"), "{err}");
	assert_eq!(
		kio::clock::now() - started,
		TIMEOUT,
		"the timeout did not end the policy"
	);
	assert!(run.accepts.len() >= 6, "only {} sessions", run.accepts.len());
	for (index, (peer, _)) in run.accepts.iter().enumerate() {
		assert_eq!(
			*peer,
			if index % 2 == 0 { a.clone() } else { b.clone() },
			"session {index}"
		);
	}
	assert_paced(&run.accepts, INITIAL, MAX);
}

/// A zero `initial` turns retry waiting off: every redial follows the close at once.
#[kio::test]
async fn a_zero_initial_redials_at_once() {
	let peer = url("tcp://peer:1/");
	let first = kio::clock::now();
	let mut machine = established(
		Reconnect::new(
			config(Duration::ZERO, Some(Duration::from_secs(1))),
			vec![peer.clone()],
			first,
		)
		.unwrap(),
	);
	let mut run = Run::default();

	drive(&mut machine, &[(peer, Peer::Close)], &mut run, |run| {
		run.accepts.len() == 11
	})
	.await;
	for (_, at) in &run.accepts {
		assert_eq!(*at, first, "a zero initial waited before a retry");
	}
}

/// The first walk never retries: with no session yet, its failure ends the policy at once
/// with that walk's error, however long the window. Its addresses still fall back in turn.
#[kio::test]
async fn the_first_walk_fails_fast() {
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/")];
	let peers = [
		(targets[0].clone(), Peer::Fail(Verdict::Retry)),
		(targets[1].clone(), Peer::Fail(Verdict::Retry)),
	];
	let started = kio::clock::now();
	let mut machine = Reconnect::new(config(INITIAL, None), targets.clone(), started).unwrap();
	let mut run = Run::default();
	let err = drive(&mut machine, &peers, &mut run, |_| false)
		.await
		.unwrap()
		.expect_err("the first walk failed");
	assert!(matches!(err, TestError::Dial), "{err}");
	assert_eq!(run.dials, targets, "the walk tried every address once");
	assert!(run.events.is_empty(), "retried: {:?}", run.events);
	assert_eq!(kio::clock::now(), started, "gave up without waiting");
}

/// A first session closed before the peer accepted its credential ends the policy with its
/// close reason, like a failed first walk: it is how a peer refuses a session that is
/// already live, such as a rejected credential on moq-lite 03 or later. Tokens replaced
/// since change nothing.
#[kio::test]
async fn a_first_session_closed_before_acceptance_fails_fast() {
	let peer = url("tcp://peer:1/");
	let tokens = auth::Tokens::new(vec!["old".parse().unwrap()]);
	let started = kio::clock::now();
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], started)
		.unwrap()
		.with_tokens(tokens.clone());
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	tokens.set(vec!["new".parse().unwrap()]);
	kio::clock::sleep(Config::default().backoff.healthy / 2).await;
	run.servers
		.remove(0)
		.abort(Error::Stream(crate::StreamError::Unauthorized));
	let ended = drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |_| false).await;
	assert!(
		matches!(ended, Some(Err(TestError::Net(_)))),
		"the refusal was retried: {ended:?}"
	);
	assert_eq!(run.dials.len(), 1, "redialed after the refusal");
	assert!(run.events.is_empty(), "retried: {:?}", run.events);
}

/// A first session closed for lack of capacity, unlike any other refusal, backs off and redials
/// until the peer admits one, establishing nothing meanwhile.
#[kio::test]
async fn a_busy_first_session_retries_until_admitted() {
	use crate::SessionError;
	let peer = url("tcp://peer:1/");
	let busy = Peer::Refuse(SessionError::TooManyRequests);
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), busy.clone())], &mut run, |run| {
		run.accepts.len() == 5
	})
	.await;
	assert_paced(&run.accepts, INITIAL, MAX);
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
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
		let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap();
		let mut run = Run::default();
		drive(&mut machine, &[(peer.clone(), busy.clone())], &mut run, |run| {
			!run.accepts.is_empty()
		})
		.await;
		let ended = drive(
			&mut machine,
			&[(peer.clone(), Peer::Refuse(code.clone()))],
			&mut run,
			|_| false,
		)
		.await;
		assert!(
			matches!(&ended, Some(Err(TestError::Net(Error::Session(got)))) if *got == code),
			"{ended:?}"
		);
		assert_eq!(run.dials.len(), 2, "redialed after {code:?}");
	}
}

/// Connecting once and the retry window both still end a policy whose peer stays busy.
#[kio::test]
async fn a_busy_peer_is_bounded() {
	let peer = url("tcp://peer:1/");
	for (busy, expected) in [
		(
			Peer::Refuse(crate::SessionError::TooManyRequests),
			Error::from(crate::SessionError::TooManyRequests).to_string(),
		),
		(Peer::Fail(Verdict::Busy), TestError::Dial.to_string()),
	] {
		let peers = [(peer.clone(), busy)];
		let once = Config {
			once: true,
			..Default::default()
		};
		let mut machine = Reconnect::new(once, vec![peer.clone()], kio::clock::now()).unwrap();
		let mut run = Run::default();
		let err = (drive(&mut machine, &peers, &mut run, |_| false).await.unwrap()).unwrap_err();
		assert_eq!((err.to_string(), run.dials.len()), (expected.clone(), 1));

		let window = Duration::from_secs(1);
		let started = kio::clock::now();
		let mut machine = Reconnect::new(config(INITIAL, Some(window)), vec![peer.clone()], started).unwrap();
		let mut run = Run::default();
		let err = (drive(&mut machine, &peers, &mut run, |_| false).await.unwrap()).unwrap_err();
		assert!(
			matches!(&err, TestError::Policy(Failure::Exhausted { last: Some(last), .. }) if *last == expected),
			"{err:?}"
		);
		assert!(run.dials.len() > 1);
		assert_eq!(kio::clock::now() - started, window);
	}
}

/// A busy address keeps a first walk worth repeating whichever address fails after it, but not
/// past one whose answer settles the walk.
#[kio::test]
async fn a_busy_address_retries_the_first_walk() {
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/")];
	for (verdicts, retries) in [
		([Verdict::Busy, Verdict::Retry], true),
		([Verdict::Retry, Verdict::Busy], true),
		([Verdict::Busy, Verdict::Unusable], true),
		([Verdict::Busy, Verdict::Settled], false),
	] {
		let mut machine =
			Reconnect::<_, TestError>::new(config(INITIAL, None), targets.clone(), kio::clock::now()).unwrap();
		for verdict in verdicts {
			assert!(matches!(next(&mut machine).await, Action::Dial(_)));
			machine.failed(kio::clock::now(), TestError::Dial, verdict);
		}
		if !retries {
			assert!(matches!(next(&mut machine).await, Action::Done(Err(_))), "{verdicts:?}");
			continue;
		}
		assert!(matches!(next(&mut machine).await, Action::Retrying(_)), "{verdicts:?}");
		// The next walk starts over: one that finds no busy address fails fast.
		for _ in &targets {
			assert!(matches!(next(&mut machine).await, Action::Dial(_)));
			machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
		}
		assert!(matches!(next(&mut machine).await, Action::Done(Err(_))), "{verdicts:?}");
	}
}

/// The peer accepting the connection credential establishes the policy however soon the
/// session then drops: its close, and the failed walk after it, back off and retry like any
/// later failure.
#[kio::test]
async fn an_accepted_session_establishes_the_policy() {
	let peer = url("tcp://peer:1/");
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	let accepted = kio::clock::now();
	kio::wait(|waiter| machine.session().expect("live").poll_accepted(waiter)).await;
	assert!(
		kio::clock::now() - accepted < Config::default().backoff.healthy / 10,
		"the AUTH_OK came late"
	);
	run.servers
		.remove(0)
		.abort(Error::Stream(crate::StreamError::Unauthorized));
	let ended = drive(&mut machine, &[(peer, Peer::Fail(Verdict::Retry))], &mut run, |run| {
		run.dials.len() == 3
	})
	.await;
	assert!(ended.is_none(), "an established policy gave up");
	assert_eq!(run.events, ["established", "offline", "retrying"]);
}

/// A healthy session's drop redials within 50-200 ms by default, rather than the 0.5-1 s a
/// 1 s first delay waited, and a caller that raised `initial` to spare its peer gets that pace.
#[kio::test]
async fn a_healthy_drop_redials_after_a_jittered_initial_delay() {
	let ms = Duration::from_millis;
	for (initial, range) in [(None, ms(50)..=ms(200)), (Some(ms(2_000)), ms(500)..=ms(2_000))] {
		let peer = url("tcp://peer:1/");
		let mut config = Config::default();
		if let Some(initial) = initial {
			config.backoff.initial = initial;
		}
		let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
		let mut run = Run::default();
		let mut drops = Vec::new();
		for round in 1..=8 {
			drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
				run.accepts.len() == round
			})
			.await;
			kio::clock::sleep(config.backoff.healthy).await;
			drops.push(kio::clock::now());
			run.servers
				.remove(0)
				.abort(Error::Stream(crate::StreamError::Unauthorized));
		}
		drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
			run.accepts.len() == 9
		})
		.await;

		let waits: Vec<_> = drops
			.iter()
			.zip(&run.accepts[1..])
			.map(|(drop, (_, accept))| *accept - *drop)
			.collect();
		for wait in &waits {
			assert!(
				range.contains(wait),
				"redialed {wait:?} after a healthy drop, outside {range:?}: {waits:?}"
			);
		}
	}
}

/// A version that never answers the connection credential (moq-lite-04) keeps the uptime
/// bar: a session closed before it is a refusal, and one that outlives it establishes.
#[kio::test]
async fn a_silent_version_is_established_by_uptime() {
	let lite04: crate::Version = "moq-lite-04".parse().unwrap();
	for healthy in [false, true] {
		let mut machine =
			Reconnect::<Url, TestError>::new(config(INITIAL, None), vec![url("tcp://peer:1/")], kio::clock::now())
				.unwrap();
		assert!(matches!(next(&mut machine).await, Action::Dial(_)));
		let (client, server, _) = handshake_with(lite04, false).await;
		machine.connected(kio::clock::now(), client);

		let healthy_bar = Config::default().backoff.healthy;
		kio::clock::sleep(if healthy { healthy_bar } else { healthy_bar / 2 }).await;
		assert!(
			machine
				.session()
				.expect("live")
				.poll_accepted(&kio::Waiter::noop())
				.is_pending(),
			"moq-lite-04 has no answer to accept with"
		);
		if healthy {
			assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
		}
		server.abort(Error::Stream(crate::StreamError::Unauthorized));
		match next_any(&mut machine).await {
			Action::Offline(_) => assert!(healthy, "a refusal before the bar was retried"),
			Action::Done(res) => assert!(!healthy && res.is_err(), "a healthy session gave up: {res:?}"),
			_ => panic!("unexpected action"),
		}
	}
}

/// A GOAWAY before any answer (moq-lite-04 never sends one) establishes the session.
/// A delayed next poll still measures handover from the GOAWAY.
#[kio::test]
async fn an_early_goaway_establishes_the_session_it_drains() {
	let lite04: crate::Version = "moq-lite-04".parse().unwrap();
	let mut machine =
		Reconnect::<Url, TestError>::new(config(INITIAL, None), vec![url("tcp://peer:1/")], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, server, _) = handshake_with(lite04, false).await;
	machine.connected(kio::clock::now(), client.clone());
	server.goaway(goaway::Goaway::new()).unwrap();

	let Action::Established(established) = next_any(&mut machine).await else {
		panic!("the drained session was never established");
	};
	assert!(*established == client, "established another session");
	assert_eq!(machine.session(), Some(&client));
	let deadline = kio::clock::now().saturating_add(machine.core.config.goaway.handover);
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert_eq!(machine.predecessor().unwrap().1, deadline);
	assert!(machine.session().is_none(), "the drained session left the live slot");
	drop(server);
}

/// On a version that answers the connection credential (moq-lite-07), uptime is no
/// answer: a session up well past the healthy bar without its AUTH_OK is never established,
/// and its close ends the policy as a refusal.
#[kio::test]
async fn an_unanswered_session_is_not_established_by_uptime() {
	let peer = url("tcp://peer:1/");
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Config::default().backoff.healthy * 10).await;
	let action = machine.poll(kio::clock::now(), &kio::Waiter::noop());
	assert!(matches!(action, Action::Wait(Some(_))), "{action:?}");
	run.servers
		.remove(0)
		.abort(Error::Stream(crate::StreamError::Unauthorized));
	let ended = drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |_| false).await;
	assert!(
		matches!(ended, Some(Err(TestError::Net(_)))),
		"the unanswered session was retried: {ended:?}"
	);
	assert_eq!(run.dials.len(), 1, "redialed after the refusal");
	assert!(run.events.is_empty(), "established or retried: {:?}", run.events);
}

/// A peer that answers the connection credential and has not by the connect deadline fails
/// the dial like a stalled handshake, closing the session: the first ends the policy with the
/// timeout, and once a session was established, the walk retries.
#[kio::test]
async fn an_unanswered_session_times_out_at_the_connect_deadline() {
	let timeout = Config::default().timeout.expect("a default connect deadline");
	for retries in [false, true] {
		let peer = url("tcp://peer:1/");
		let started = kio::clock::now();
		let machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], started).unwrap();
		let mut machine = if retries { established(machine) } else { machine };
		let mut run = Run::default();
		let ended = drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
			run.dials.len() == 2
		})
		.await;
		kio::clock::timeout(Duration::from_secs(1), run.servers[0].closed())
			.await
			.expect("the timed out session stayed open");
		match retries {
			false => {
				assert!(
					matches!(ended, Some(Err(TestError::Policy(Failure::Timeout(after)))) if after == timeout),
					"{ended:?}"
				);
				assert_eq!(kio::clock::now() - started, timeout, "gave up off the deadline");
				assert!(run.events.is_empty(), "{:?}", run.events);
			}
			true => {
				assert!(ended.is_none(), "an established policy gave up: {ended:?}");
				assert_eq!(run.events, ["retrying"]);
			}
		}
	}
}

/// The caller words the error of a dial past its deadline, whether the dial never connected or
/// its session went unanswered, and that error is what the retry, the next dial, and giving up
/// report. A dial that was never answered never started, so it keeps the policy's own.
#[kio::test]
async fn an_expired_dial_reports_the_callers_error() {
	const TIMEOUT: Duration = Duration::from_secs(1);
	for stalled in [Peer::Hang, Peer::Withhold] {
		let peer = url("tcp://peer:1/");
		let dials = Dials::new();
		let failures = answer(&dials, |n| match n {
			2 => Reply::Hold,
			_ => Reply::Sign,
		});
		let mut config = config(Duration::ZERO, Some(TIMEOUT * 3));
		config.timeout = Some(TIMEOUT);
		let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let record = seen.clone();
		let mut machine = established(
			Reconnect::new(config, vec![peer.clone()], kio::clock::now())
				.unwrap()
				.with_dials(dials)
				.with_expired(move |failure| {
					record.lock().unwrap().push(failure);
					TestError::Dial
				}),
		);
		let ended = drive(&mut machine, &[(peer, stalled)], &mut Run::default(), |_| false).await;
		let last = TestError::Dial.to_string();
		assert!(
			matches!(&ended, Some(Err(TestError::Policy(Failure::Exhausted { last: Some(cause), .. }))) if *cause == last),
			"{ended:?}"
		);
		assert_eq!(
			*seen.lock().unwrap(),
			[Failure::Timeout(TIMEOUT), Failure::Timeout(TIMEOUT)]
		);
		assert_eq!(
			*failures.lock().unwrap(),
			[None, Some(last), Some(Failure::Timeout(TIMEOUT).to_string())]
		);
	}
}

/// A GOAWAY establishes the policy however soon it comes, since a refusal never drains a
/// session. A client started while its relay drains follows the GOAWAY, and when the relay
/// then exits, the replacement's close and the failed walks after it retry rather than end.
#[kio::test]
async fn a_goaway_before_healthy_establishes_the_policy() {
	for restart in [Restart::Redial, Restart::Handoff] {
		let peer = url("tcp://peer:1/");
		let mut config = config(INITIAL, None);
		config.restart = restart;
		let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
		let mut run = Run::default();
		// Withheld, so only the GOAWAY can establish the policy before the relay exits.
		drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
			!run.accepts.is_empty()
		})
		.await;

		run.servers[0].goaway(goaway::Goaway::new()).unwrap();
		// `Redial` follows it to a replacement on the draining relay; `Handoff` serves on,
		// since the session is not yet healthy.
		if restart == Restart::Redial {
			drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
				run.accepts.len() == 2
			})
			.await;
		} else {
			// Delivered before the relay exits, as at a drain's deadline.
			kio::clock::sleep(Config::default().backoff.healthy / 10).await;
		}

		// The relay exits before any session it served was healthy, and stays down.
		for server in run.servers.drain(..) {
			server.abort(Error::Stream(crate::StreamError::Cancel));
		}
		let dials = run.dials.len();
		let ended = drive(&mut machine, &[(peer, Peer::Fail(Verdict::Retry))], &mut run, |run| {
			run.dials.len() == dials + 2
		})
		.await;
		assert!(
			ended.is_none(),
			"{restart:?}: a drained first session gave up: {ended:?}"
		);
	}
}

/// A zero window is a real bound, not "unlimited": a retry's failure gives up at once. A
/// peer that keeps serving is unaffected.
#[kio::test]
async fn a_zero_timeout_gives_up_at_the_first_retry() {
	let peer = url("tcp://peer:1/");
	let started = kio::clock::now();
	let mut machine =
		established(Reconnect::new(config(INITIAL, Some(Duration::ZERO)), vec![peer.clone()], started).unwrap());
	let mut run = Run::default();
	let err = drive(
		&mut machine,
		&[(peer.clone(), Peer::Fail(Verdict::Retry))],
		&mut run,
		|_| false,
	)
	.await
	.unwrap()
	.expect_err("a failed walk kept retrying");
	assert!(matches!(err, TestError::Policy(Failure::Exhausted { .. })), "{err}");
	assert_eq!(run.dials, std::slice::from_ref(&peer), "the walk dialed once");
	assert_eq!(kio::clock::now(), started, "gave up without waiting");

	let mut machine = Reconnect::new(config(INITIAL, Some(Duration::ZERO)), vec![peer.clone()], started).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	assert!(machine.session().is_some(), "a zero window refused the first dial");
}

/// The window is checked when a retry's wait ends, not when it began: a poll that comes
/// late, as after the device slept, gives up rather than dialing past the window.
#[test]
fn a_late_poll_past_the_window_gives_up() {
	let started = Instant::now();
	let config = config(INITIAL, Some(Duration::from_secs(1)));
	let mut machine =
		established(Reconnect::<Url, TestError>::new(config, vec![url("tcp://peer:1/")], started).unwrap());
	let waiter = kio::Waiter::noop();
	assert!(matches!(machine.poll(started, &waiter), Action::Dial(_)));
	machine.failed(started, TestError::Dial, Verdict::Retry);
	assert!(matches!(machine.poll(started, &waiter), Action::Retrying(_)));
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
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/"), url("tcp://c:1/")];
	let peers = [
		(targets[0].clone(), Peer::Fail(Verdict::Retry)),
		(targets[1].clone(), Peer::Fail(Verdict::Unusable)),
		(targets[2].clone(), Peer::Serve),
	];
	let started = kio::clock::now();
	let mut machine = Reconnect::new(Config::default(), targets.clone(), started).unwrap();
	let mut run = Run::default();

	drive(&mut machine, &peers, &mut run, |run| !run.accepts.is_empty()).await;
	assert_eq!(run.dials, targets, "every address in order");
	assert_eq!(
		run.accepts,
		[(targets[2].clone(), started)],
		"no wait between addresses"
	);
	assert!(machine.session().is_some());
}

/// A black-holed address with a fallback gets the fixed bound; the last one runs to the
/// connect timeout.
#[kio::test]
async fn only_an_address_with_a_fallback_is_bounded() {
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/")];
	let peers = [(targets[0].clone(), Peer::Hang), (targets[1].clone(), Peer::Hang)];
	let mut config = Config::default();
	config.backoff.timeout = Some(Duration::from_secs(1));
	let started = kio::clock::now();
	let mut machine = established(Reconnect::new(config, targets.clone(), started).unwrap());
	let mut run = Run::default();

	let err = drive(&mut machine, &peers, &mut run, |_| false)
		.await
		.unwrap()
		.expect_err("nothing answered");
	assert_eq!(run.events, ["abandon", "abandon", "retrying"]);
	assert_eq!(run.dials, targets, "a walk under way finishes past the retry window");
	let connect = config.timeout.unwrap();
	assert_eq!(kio::clock::now() - started, ATTEMPT + connect);
	// The give-up names the last address's connect timeout as its cause.
	let last = Failure::Timeout(connect).to_string();
	assert!(
		matches!(&err, TestError::Policy(Failure::Exhausted { last: Some(cause), .. }) if *cause == last),
		"{err}"
	);
}

/// A settled answer from one address ends the walk instead of being buried by another's
/// transport failure, and the policy retries after a backoff.
#[kio::test]
async fn a_settled_answer_stops_the_walk() {
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/")];
	let peers = [
		(targets[0].clone(), Peer::Fail(Verdict::Settled)),
		(targets[1].clone(), Peer::Serve),
	];
	let mut machine = established(
		Reconnect::new(
			config(INITIAL, Some(Duration::from_secs(1))),
			targets.clone(),
			kio::clock::now(),
		)
		.unwrap(),
	);
	let mut run = Run::default();

	drive(&mut machine, &peers, &mut run, |run| run.dials.len() == 2).await;
	assert_eq!(
		run.dials,
		[targets[0].clone(), targets[0].clone()],
		"the walk stopped at the answer"
	);
	assert_eq!(run.events, ["retrying"]);
}

/// One unusable address must not turn another's transient failure terminal, but a walk
/// with nothing else ends on it.
#[kio::test]
async fn an_unusable_address_ends_only_a_walk_without_hope() {
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/")];
	let peers = [
		(targets[0].clone(), Peer::Fail(Verdict::Retry)),
		(targets[1].clone(), Peer::Fail(Verdict::Unusable)),
	];
	let mut machine = established(Reconnect::new(config(INITIAL, None), targets.clone(), kio::clock::now()).unwrap());
	let mut run = Run::default();
	drive(&mut machine, &peers, &mut run, |run| run.dials.len() == 4).await;
	assert_eq!(run.events, ["retrying"], "an unlimited window keeps retrying");

	let lone = url("tcp://c:1/");
	let started = kio::clock::now();
	let mut machine = established(Reconnect::new(config(INITIAL, None), vec![lone.clone()], started).unwrap());
	let err = drive(
		&mut machine,
		&[(lone, Peer::Fail(Verdict::Unusable))],
		&mut Run::default(),
		|_| false,
	)
	.await
	.unwrap()
	.expect_err("an unusable address connected");
	assert!(matches!(err, TestError::Dial), "{err}");
	assert_eq!(kio::clock::now(), started, "ended without waiting");
}

/// After a first session, a settled answer such as a refused credential retries with backoff
/// for as long as it repeats, whether or not the tokens changed.
#[kio::test]
async fn a_settled_answer_retries_once_established() {
	let peer = url("tcp://peer:1/");
	let mut machine =
		established(Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap());

	for _ in 0..3 {
		let Action::Dial(_) = next(&mut machine).await else {
			panic!("expected a dial")
		};
		machine.failed(kio::clock::now(), TestError::Dial, Verdict::Settled);
		assert!(matches!(next(&mut machine).await, Action::Retrying(_)));
	}
}

/// Before any session, a settled answer ends the policy at once, even for tokens replaced
/// since the dial: the first walk fails fast.
#[kio::test]
async fn a_first_settled_answer_fails_fast() {
	let peer = url("tcp://peer:1/");
	let tokens = auth::Tokens::new(vec!["old".parse().unwrap()]);
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now())
		.unwrap()
		.with_tokens(tokens.clone());

	let Action::Dial(_) = next(&mut machine).await else {
		panic!("expected a dial")
	};
	tokens.set(vec!["new".parse().unwrap()]);
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Settled);
	assert!(matches!(next(&mut machine).await, Action::Done(Err(TestError::Dial))));
}

/// A dial the peer refuses before any session answers the connection credential it carried,
/// and settles the walk at that address. The next dial presents the credential again, which
/// reads as unanswered until its peer answers.
#[kio::test]
async fn a_refused_dial_answers_its_connection_credential() {
	let targets = vec![url("tcp://a:1/"), url("tcp://b:1/")];
	let tokens = auth::Tokens::new(vec!["primary".parse().unwrap(), "extra".parse().unwrap()]);
	let mut machine = established(
		Reconnect::new(config(INITIAL, None), targets.clone(), kio::clock::now())
			.unwrap()
			.with_tokens(tokens.clone()),
	);
	let refused = || Error::Session(crate::SessionError::Unauthorized);
	let primary = tokens.watch(&"primary".parse().unwrap());

	let Action::Dial(dial) = next(&mut machine).await else {
		panic!("expected a dial")
	};
	assert_eq!(dial.target, targets[0]);
	machine.refused(kio::clock::now(), TestError::Dial, refused());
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
	assert!(
		matches!(next(&mut machine).await, Action::Retrying(_)),
		"the walk went on"
	);

	let Action::Dial(dial) = next(&mut machine).await else {
		panic!("expected a dial")
	};
	assert_eq!(
		dial.target, targets[0],
		"the refusal settled the walk at the first address"
	);
	assert!(primary.peek().verdict.is_none(), "the new dial kept the old refusal");
}

/// Before any session, a refused dial ends the policy at once, and the tokens' answer is the
/// refusal.
#[kio::test]
async fn a_first_refused_dial_answers_the_tokens() {
	let peer = url("tcp://peer:1/");
	let tokens = auth::Tokens::new(vec!["old".parse().unwrap()]);
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now())
		.unwrap()
		.with_tokens(tokens.clone());

	let Action::Dial(_) = next(&mut machine).await else {
		panic!("expected a dial")
	};
	machine.refused(
		kio::clock::now(),
		TestError::Dial,
		Error::Session(crate::SessionError::Unauthorized),
	);
	assert!(matches!(next(&mut machine).await, Action::Done(Err(TestError::Dial))));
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
	let peer = url("tcp://peer:1/");
	let tokens = auth::Tokens::new(Vec::new());
	let mut machine =
		established(Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap())
			.with_tokens(tokens.clone());
	let mut run = Run::default();

	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	tokens.handle().abort(Error::Stream(crate::StreamError::App(9)));
	run.servers.clear();
	let ended = drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |_| false).await;
	assert!(
		matches!(
			ended,
			Some(Err(TestError::Net(Error::Stream(crate::StreamError::App(9)))))
		),
		"the policy kept redialing on an ended auth handle"
	);
	assert_eq!(run.accepts.len(), 1);
}

/// Connecting once, a GOAWAY ends the policy cleanly and a close ends it with its reason.
#[kio::test]
async fn connecting_once_ends_with_the_session() {
	let peer = url("tcp://peer:1/");
	let config = Config {
		once: true,
		..Default::default()
	};

	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let ended = drive(
		&mut machine,
		&[(peer.clone(), Peer::Goaway(String::new()))],
		&mut Run::default(),
		|_| false,
	)
	.await;
	assert!(matches!(ended, Some(Ok(()))), "a GOAWAY is the cue to leave");

	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let ended = drive(
		&mut machine,
		&[(peer.clone(), Peer::Close)],
		&mut Run::default(),
		|_| false,
	)
	.await;
	assert!(
		matches!(ended, Some(Err(TestError::Net(_)))),
		"the close reason ends it"
	);

	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let ended = drive(
		&mut machine,
		&[(peer, Peer::Fail(Verdict::Retry))],
		&mut Run::default(),
		|_| false,
	)
	.await;
	assert!(
		matches!(ended, Some(Err(TestError::Dial))),
		"a failed dial is not retried"
	);
}

/// A target dialing fixed socket addresses cannot follow a redirect.
#[kio::test]
async fn a_fixed_target_refuses_a_redirect() {
	let peer = url("moqt://relay.example:4443/");
	let moved = url("moqt://relay.example:5443/");
	let mut machine = Reconnect::new(Config::default(), vec![Fixed(peer.clone())], kio::clock::now()).unwrap();
	let ended = drive(
		&mut machine,
		&[(peer, Peer::Goaway(moved.to_string()))],
		&mut Run::default(),
		|_| false,
	)
	.await;
	assert!(matches!(ended, Some(Err(TestError::Policy(Failure::Fixed)))));
}

/// A redirect the policy refuses ends it rather than redialing the address the peer leaves.
#[kio::test]
async fn a_refused_redirect_is_terminal() {
	let peer = url("moqt://relay.example:4443/");
	let mut machine = Reconnect::new(Config::default(), vec![peer.clone()], kio::clock::now()).unwrap();
	let ended = drive(
		&mut machine,
		&[(peer, Peer::Goaway("moqt://elsewhere.example/".into()))],
		&mut Run::default(),
		|_| false,
	)
	.await;
	assert!(matches!(ended, Some(Err(TestError::Policy(Failure::Refused(_))))));
}

/// A healthy session's GOAWAY migrates at once to the named address, and the drained
/// predecessor closes as soon as the replacement serves and it carries nothing.
#[kio::test]
async fn a_healthy_goaway_hands_over_to_the_redirect() {
	let a = url("tcp://peer:1/");
	let b = url("tcp://peer:2/");
	let mut machine = Reconnect::new(Config::default(), vec![a.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(a.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	// Past the healthy bar, the GOAWAY is a handover, not a failure.
	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::redirect(b.to_string())).unwrap();
	let peers = [(a.clone(), Peer::Serve), (b.clone(), Peer::Serve)];
	let migrated = kio::clock::now();
	drive(&mut machine, &peers, &mut run, |run| run.events.contains(&"retired")).await;
	assert_eq!(run.dials, [a.clone(), b.clone()]);
	assert_eq!(run.accepts[1], (b.clone(), migrated), "migrated without a backoff");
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
	let peers = [(a.clone(), Peer::Serve), (b.clone(), Peer::Fail(Verdict::Retry))];
	drive(&mut machine, &peers, &mut run, |run| run.accepts.len() == 3).await;
	assert_eq!(
		&run.dials[2..],
		[b, a.clone()],
		"one failed dial to the dead target, then the configured one"
	);
	assert_eq!(run.accepts[2].0, a);
	assert_eq!(machine.targets(), [a]);
}

/// A replacement the peer has not yet accepted does not serve: a predecessor that retires
/// meanwhile leaves the connection offline, and the replacement reports
/// [`Action::Established`] only once the peer answers, however long that takes.
#[kio::test]
async fn an_unanswered_replacement_does_not_serve() {
	const HANDOVER: Duration = Duration::from_millis(500);
	let peer = url("tcp://peer:1/");
	let mut config = Config::default();
	config.goaway.handover = HANDOVER;
	let healthy = config.backoff.healthy;
	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	drive(&mut machine, &[(peer, Peer::Withhold)], &mut run, |run| {
		run.accepts.len() == 2
	})
	.await;
	let connected = run.accepts[1].1;
	assert_eq!(run.events, ["established", "migrating"]);
	assert!(matches!(next_any(&mut machine).await, Action::Retired));
	assert!(matches!(next_any(&mut machine).await, Action::Offline(None)));
	assert_eq!(
		kio::clock::now() - connected,
		HANDOVER,
		"the idle predecessor closed early"
	);
	kio::clock::sleep(healthy * 10).await;
	let action = machine.poll(kio::clock::now(), &kio::Waiter::noop());
	assert!(
		matches!(action, Action::Wait(Some(_))),
		"established by uptime: {action:?}"
	);

	let mut requests = run.withheld.remove(0);
	let request = kio::wait(|waiter| requests.poll_next(waiter))
		.await
		.expect("the credential");
	let _issued = request.accept(auth::Grant::all());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
}

/// Our handover window caps the peer's GOAWAY deadline, and a predecessor retiring while
/// no replacement serves leaves the connection offline.
#[kio::test]
async fn the_handover_takes_the_earlier_deadline() {
	const HANDOVER: Duration = Duration::from_millis(500);
	let peer = url("tcp://peer:1/");
	let mut config = Config::default();
	config.goaway.handover = HANDOVER;
	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0]
		.goaway(goaway::Goaway::new().with_timeout(Some(Duration::from_secs(3600))))
		.unwrap();
	let drained = kio::clock::now();
	drive(&mut machine, &[(peer, Peer::Hang)], &mut run, |run| {
		run.events.contains(&"offline")
	})
	.await;
	assert_eq!(run.events, ["established", "migrating", "retired", "offline"]);
	assert_eq!(
		kio::clock::now() - drained,
		HANDOVER,
		"a longer peer deadline must not extend our cap"
	);

	let goaway = Handover::default();
	assert_eq!(goaway.handover(None), Duration::from_secs(10), "no deadline: ours");
	assert_eq!(
		goaway.handover(Some(Duration::from_secs(3))),
		Duration::from_secs(3),
		"a shorter peer deadline wins: it force-closes then anyway"
	);
}

/// A replacement that connects after the predecessor retired mid-dial does not serve until
/// it is established, so the offline the retirement queued is still reported first.
#[kio::test]
async fn a_retirement_mid_dial_is_offline_until_the_replacement_is_established() {
	const HANDOVER: Duration = Duration::from_millis(500);
	let peer = url("tcp://peer:1/");
	let mut config = Config::default();
	config.goaway.handover = HANDOVER;
	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Migrating));
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	// The dial outlasts the handover, so the predecessor retires with nothing serving.
	assert!(matches!(next(&mut machine).await, Action::Retired));

	let (client, _server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Offline(None)), "{action:?}");
	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Established(_)), "{action:?}");
	assert!(machine.session().is_some());
}

/// A one-shot policy ends cleanly on a GOAWAY naming no URI, as on any other, under
/// every restart policy and whether or not the session was healthy.
#[kio::test]
async fn a_one_shot_policy_ends_on_a_restart() {
	for restart in [Restart::Redial, Restart::Handoff] {
		let peer = url("tcp://peer:1/");
		let mut config = config(INITIAL, Some(Duration::from_secs(1)));
		config.restart = restart;
		config.once = true;
		let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
		let mut run = Run::default();
		let end = drive(&mut machine, &[(peer, Peer::Goaway(String::new()))], &mut run, |_| {
			false
		})
		.await;
		assert!(matches!(end, Some(Ok(()))), "{restart:?}: {end:?}");
		assert_eq!(run.dials.len(), 1, "{restart:?} redialed");
	}
}

/// The actions a policy asks for until it only waits, by name.
async fn settle(machine: &mut Reconnect<Url, TestError>) -> Vec<&'static str> {
	let mut events = Vec::new();
	while let Ok(action) = kio::clock::timeout(Duration::from_secs(60), next(machine)).await {
		events.push(match action {
			Action::Migrating => "migrating",
			Action::Retired => "retired",
			Action::Offline(_) => "offline",
			other => panic!("expected the policy to wait, got {other:?}"),
		});
	}
	events
}

/// Under [`Restart::Handoff`] a healthy session's empty-URI GOAWAY redials the same address once
/// while the drained session serves, so a replacement already serving beside the draining
/// process takes over and the drained session retires once it carries nothing.
#[kio::test]
async fn a_handoff_restart_moves_to_a_replacement() {
	let peer = url("tcp://peer:1/");
	let mut config = config(INITIAL, Some(Duration::from_secs(1)));
	config.restart = Restart::Handoff;
	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	let goaway = kio::clock::now();
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		run.accepts.len() == 2
	})
	.await;
	assert_eq!(run.accepts[1].1, goaway, "the redial waited");
	assert_eq!(run.events, ["established", "migrating"]);
	assert_eq!(settle(&mut machine).await, ["retired"]);
	assert!(machine.session().is_some(), "the replacement serves");
	assert_eq!(run.dials.len(), 2);
}

/// Under [`Restart::Handoff`] a redial that reaches the draining process again, drained before
/// it is healthy, changes nothing while the peer keeps it: no further redial. Its close then
/// reconnects like any drop.
#[kio::test]
async fn a_handoff_restart_redials_once_until_the_session_closes() {
	let peer = url("tcp://peer:1/");
	let mut config = config(INITIAL, Some(Duration::from_secs(1)));
	config.restart = Restart::Handoff;
	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	drive(
		&mut machine,
		&[(peer.clone(), Peer::Goaway(String::new()))],
		&mut run,
		|run| run.accepts.len() == 2,
	)
	.await;
	assert_eq!(run.events, ["established", "migrating"]);
	assert_eq!(settle(&mut machine).await, ["retired"], "the policy left the session");
	assert_eq!(run.dials.len(), 2, "redialed the draining process again");

	run.servers
		.remove(1)
		.abort(Error::Session(crate::SessionError::GoawayTimeout));
	run.events.clear();
	drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |run| {
		run.accepts.len() == 3
	})
	.await;
	assert_eq!(run.events, ["offline"]);
}

/// Once established, a session closed for a protocol violation or a refused credential
/// reconnects like any other close: the policy does not judge the error's kind.
#[kio::test]
async fn a_session_closed_for_any_reason_reconnects() {
	for reason in [
		Error::ProtocolViolation,
		Error::Stream(crate::StreamError::Unauthorized),
		Error::Expired,
	] {
		let peer = url("tcp://peer:1/");
		let mut machine =
			established(Reconnect::new(Config::default(), vec![peer.clone()], kio::clock::now()).unwrap());
		let mut run = Run::default();
		drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
			!run.accepts.is_empty()
		})
		.await;

		run.servers.remove(0).abort(reason);
		drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |run| {
			run.accepts.len() == 2
		})
		.await;
		assert_eq!(run.events, ["offline"]);
	}
}

/// A live session on a fallback, ready to probe, with its peer's server side.
async fn on_fallback(config: Config) -> (Reconnect<Url, TestError>, Session) {
	let peer = url("https://peer:1/");
	let mut machine = Reconnect::new(config, vec![peer.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	machine.fallback(kio::clock::now());
	(machine, run.servers.remove(0))
}

/// The next action, which must be a probe; returns when it was asked for.
async fn probe(machine: &mut Reconnect<Url, TestError>) -> Instant {
	match next(machine).await {
		Action::Probe(_) => kio::clock::now(),
		other => panic!("expected a probe, got {other:?}"),
	}
}

/// A session on a fallback probes the preferred transport and, once a probe gets through,
/// moves to it make-before-break: the fallback session sends a GOAWAY and drains as the
/// predecessor while the probe finishes its handshake, closes as soon as the replacement
/// serves and it carries nothing, and nothing goes offline in between.
#[kio::test]
async fn a_fallback_session_moves_to_the_preferred_transport() {
	let started = kio::clock::now();
	let (mut machine, fallback_server) = on_fallback(Config::default()).await;

	let first = probe(&mut machine).await;
	let waited = first - started;
	assert!(
		waited >= PROBE_INITIAL / 2 && waited <= PROBE_INITIAL,
		"the first probe waited {waited:?}"
	);
	// The preferred transport is still out, so the fallback keeps serving.
	assert!(!machine.probed(kio::clock::now(), Err(TestError::Dial)));
	assert!(machine.predecessor().is_none());

	let second = probe(&mut machine).await;
	assert!(second - first >= PROBE_INITIAL, "the wait never doubled");
	let fallback = machine.session().unwrap().clone();
	assert!(machine.probed(kio::clock::now(), Ok(())));
	assert!(matches!(next(&mut machine).await, Action::Migrating));
	assert!(
		machine.predecessor().is_some(),
		"the fallback session must drain rather than drop"
	);
	assert!(fallback.poll_closed(&kio::Waiter::noop()).is_pending());
	// The fallback's peer learns it is moving.
	kio::clock::sim::idle().await;
	assert!(matches!(
		fallback_server.draining().poll(&kio::Waiter::noop()),
		Poll::Ready(Ok(_))
	));
	let (preferred, _preferred_server) = handshake().await;
	machine.connected(kio::clock::now(), preferred);

	// Idle, so the predecessor closes once the preferred session serves.
	assert!(matches!(next(&mut machine).await, Action::Retired));
	assert!(fallback.poll_closed(&kio::Waiter::noop()).is_ready());
	assert!(machine.predecessor().is_none());
	assert!(
		machine
			.session()
			.unwrap()
			.poll_closed(&kio::Waiter::noop())
			.is_pending()
	);
	// Off the fallback, nothing probes anymore.
	assert!(matches!(
		machine.poll(kio::clock::now(), &kio::Waiter::noop()),
		Action::Wait(None)
	));
}

/// A peer GOAWAY that arrives with a successful probe wins: the probe is dropped, and the
/// policy follows the peer's redirect rather than a move of its own.
#[kio::test]
async fn a_peer_goaway_wins_over_a_probe() {
	let (mut machine, fallback_server) = on_fallback(Config::default()).await;
	probe(&mut machine).await;
	fallback_server
		.goaway(goaway::Goaway::new())
		.expect("the fallback peer sends a GOAWAY");
	kio::clock::sim::idle().await;
	assert!(
		!machine.probed(kio::clock::now(), Ok(())),
		"the probe hid the peer's GOAWAY"
	);
	assert!(
		!matches!(next(&mut machine).await, Action::Probe(_)),
		"the GOAWAY was never acted on"
	);
}

/// Once a probe got through, the fallback session drains as the predecessor, and a
/// redirect its peer sends while the handshake runs still decides where we go: the
/// handshake to the leaving node is dropped and the dial goes where the peer named.
#[kio::test]
async fn a_redirect_after_a_probe_got_through_is_followed() {
	let (mut machine, fallback_server) = on_fallback(Config::default()).await;
	probe(&mut machine).await;
	assert!(machine.probed(kio::clock::now(), Ok(())));
	assert!(matches!(next(&mut machine).await, Action::Migrating));

	let elsewhere = url("https://peer:2/");
	fallback_server
		.goaway(goaway::Goaway::redirect(elsewhere.to_string()))
		.expect("the fallback peer sends a GOAWAY");
	assert!(matches!(next(&mut machine).await, Action::Abandon));
	let Action::Dial(attempt) = next(&mut machine).await else {
		panic!("expected a dial");
	};
	assert_eq!(attempt.target(), &elsewhere);
	assert!(machine.predecessor().is_some(), "the redirected session still drains");
}

/// A redirect from the draining fallback's peer during the backoff after a failed
/// handshake keeps the wait, and the redial goes where the peer named.
#[kio::test]
async fn a_redirect_during_the_backoff_after_a_probe_is_followed() {
	let (mut machine, fallback_server) = on_fallback(Config::default()).await;
	probe(&mut machine).await;
	assert!(machine.probed(kio::clock::now(), Ok(())));
	assert!(matches!(next(&mut machine).await, Action::Migrating));
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	assert!(matches!(next(&mut machine).await, Action::Retrying(_)));

	let elsewhere = url("https://peer:2/");
	fallback_server
		.goaway(goaway::Goaway::redirect(elsewhere.to_string()))
		.expect("the fallback peer sends a GOAWAY");
	let Action::Dial(attempt) = next(&mut machine).await else {
		panic!("expected a redial");
	};
	assert_eq!(attempt.target(), &elsewhere);
}

/// A client and server session where the client holds a subscription the server serves,
/// so neither end is idle while the returned handles live.
async fn busy_handshake() -> (Session, Session, Vec<Box<dyn std::any::Any>>) {
	use crate::model::ProduceTest;
	let publisher = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = publisher.route("bcast", crate::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track(
			"video",
			crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
		)
		.unwrap();
	broadcast.announce().unwrap();
	let subscriber = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();

	let (client, server) = crate::transport::memory::pair({
		let mut config = crate::transport::memory::Config::default();
		config.protocol = Some(version().alpn().to_string());
		config
	});
	let dial = crate::Client::new()
		.with_versions(version().into())
		.with_subscriber(subscriber.clone());
	let serve = crate::Server::new()
		.with_versions(version().into())
		.with_publisher(publisher.consume());
	let (client, server) = futures::join!(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(kio::clock::now(), server).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
	);

	let remote = subscriber
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.expect("the broadcast resolves")
		.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"live".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut sub = remote.track("video").unwrap().subscribe(None).await.unwrap();
	sub.recv_group().await.unwrap().expect("the track ended");
	(
		client,
		server,
		vec![Box::new(sub), Box::new(track), Box::new(broadcast), Box::new(publisher)],
	)
}

/// A replacement that drops while the predecessor still serves hands back to it as
/// [`Action::Migrating`], never [`Action::Offline`]: nothing is down, and the predecessor
/// still carries a subscription. Only its retirement then takes the connection offline.
#[kio::test]
async fn a_dropped_replacement_migrates_back_to_the_serving_predecessor() {
	let a = url("tcp://peer:1/");
	let b = url("tcp://peer:2/");
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(Config::default(), vec![a], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, server, _busy) = busy_handshake().await;
	machine.connected(kio::clock::now(), client);

	kio::clock::sleep(Duration::from_secs(2)).await;
	server.goaway(goaway::Goaway::redirect(b.to_string())).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Migrating));
	let Action::Dial(attempt) = next(&mut machine).await else {
		panic!("expected the redirect's dial");
	};
	assert_eq!(attempt.target(), &b);
	let (replacement, replacement_server) = handshake().await;
	machine.connected(kio::clock::now(), replacement);
	drop(replacement_server);

	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Migrating), "{action:?}");
	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Retrying(TestError::Net(_))), "{action:?}");
	assert!(machine.session().is_none(), "the replacement is gone");
	let (predecessor, deadline) = machine.predecessor().expect("the predecessor still drains");
	assert!(predecessor.poll_closed(&kio::Waiter::noop()).is_pending());
	assert!(
		predecessor.poll_idle(&kio::Waiter::noop()).is_pending(),
		"it still serves"
	);

	// The redial waits out its backoff while the predecessor serves, and its handover still
	// bounds it: once that ends, nothing serves.
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Retired), "{action:?}");
	assert!(kio::clock::now() >= deadline);
	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Offline(None)), "{action:?}");
}

/// A replacement that closes before its idle predecessor's close starts reads as synced, its
/// snapshots released, but the predecessor serves again rather than closing over it.
#[kio::test]
async fn an_idle_predecessor_serves_again_when_its_replacement_closes_first() {
	let a = url("tcp://peer:1/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(Config::default(), vec![a.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(a, Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Migrating));
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (replacement, replacement_server) = handshake().await;
	machine.connected(kio::clock::now(), replacement.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	drop(replacement_server);
	replacement.closed().await;

	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Migrating), "{action:?}");
	assert!(
		machine.predecessor().is_some(),
		"the predecessor closed over a closed replacement"
	);
}

/// A replacement that drops once its idle predecessor has closed leaves nothing serving: it
/// reports [`Action::Offline`] after the predecessor retires, and redials. Only an open
/// replacement lets the idle predecessor close.
#[kio::test]
async fn a_dropped_replacement_goes_offline_after_its_idle_predecessor_closed() {
	let a = url("tcp://peer:1/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(Config::default(), vec![a.clone()], kio::clock::now()).unwrap();
	let mut run = Run::default();
	drive(&mut machine, &[(a, Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;

	kio::clock::sleep(Duration::from_secs(2)).await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Migrating));
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (replacement, replacement_server) = handshake().await;
	machine.connected(kio::clock::now(), replacement.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	let (predecessor, deadline) = machine.predecessor().expect("the predecessor drains");
	let predecessor = predecessor.clone();
	// A poll while the replacement serves, synced, starts the idle predecessor's close.
	let action = machine.poll(kio::clock::now(), &kio::Waiter::noop());
	assert!(matches!(action, Action::Wait(_)), "{action:?}");
	// Dropped any sooner, the replacement could report offline before the predecessor retires.
	predecessor.closed().await;
	replacement.abort(Error::Stream(crate::StreamError::Cancel));
	drop(replacement_server);

	assert!(matches!(next(&mut machine).await, Action::Retired));
	// The graceful close ended it well before its handover would.
	assert!(kio::clock::now() < deadline);
	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Offline(Some(_))), "{action:?}");
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
}

/// A target that never reaches the preferred transport keeps its fallback session and
/// probes no faster than the doubling backoff allows, capped at one every five minutes.
#[kio::test]
async fn a_target_without_the_preferred_transport_probes_no_faster_than_the_bound() {
	let (mut machine, _fallback) = on_fallback(Config::default()).await;
	let mut last = probe(&mut machine).await;
	let mut delay = PROBE_INITIAL;
	for _ in 0..8 {
		assert!(!machine.probed(kio::clock::now(), Err(TestError::Dial)));
		delay = (delay * 2).min(PROBE_MAX);
		let at = probe(&mut machine).await;
		let gap = at - last;
		assert!(
			gap >= delay / 2 && gap <= delay,
			"a probe waited {gap:?}, outside the jittered {delay:?}"
		);
		last = at;
	}
	assert_eq!(delay, PROBE_MAX, "the backoff never reached its cap");
	assert!(machine.session().is_some(), "the fallback must keep serving");
}

/// A probe that outlasts the connect timeout is abandoned and counts as a failed one.
#[kio::test]
async fn a_hung_probe_is_abandoned_at_the_connect_timeout() {
	let config = Config {
		timeout: Some(Duration::from_secs(3)),
		..Default::default()
	};
	let (mut machine, _fallback) = on_fallback(config).await;
	let asked = probe(&mut machine).await;
	assert!(matches!(next(&mut machine).await, Action::Abandon));
	assert_eq!(kio::clock::now() - asked, Duration::from_secs(3));
	// A late answer from the abandoned probe changes nothing.
	assert!(!machine.probed(kio::clock::now(), Ok(())));
	let again = probe(&mut machine).await;
	assert!(again - asked >= PROBE_INITIAL, "the abandoned probe never backed off");
}

/// The fallback session ending stops the probing: the redial that follows races afresh.
#[kio::test]
async fn a_probe_ends_with_its_fallback_session() {
	let (mut machine, fallback) = on_fallback(config(INITIAL, Some(Duration::from_secs(1)))).await;
	probe(&mut machine).await;
	drop(fallback);
	assert!(matches!(next(&mut machine).await, Action::Offline(_)));
	assert!(
		!machine.probed(kio::clock::now(), Ok(())),
		"a probe outlived its session"
	);
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
}

/// Connecting once never probes: moving to another session is a second one.
#[kio::test]
async fn connecting_once_never_probes() {
	let config = Config {
		once: true,
		..Default::default()
	};
	let (mut machine, _fallback) = on_fallback(config).await;
	kio::clock::sleep(PROBE_MAX * 2).await;
	let waiter = kio::Waiter::noop();
	assert!(matches!(
		machine.poll(kio::clock::now(), &waiter),
		Action::Established(_)
	));
	assert!(matches!(machine.poll(kio::clock::now(), &waiter), Action::Wait(None)));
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
	let mut machine = Reconnect::<Url, TestError>::new(Config::default(), targets, started).unwrap();
	let waiter = kio::Waiter::noop();

	let mut reported = Vec::new();
	let events = crate::test_tracing::capture(tracing::Level::DEBUG, || {
		assert!(matches!(machine.poll(started, &waiter), Action::Dial(_)));
		// The first address has a fallback, so it times out with an error naming it.
		assert!(matches!(
			machine.poll(started.saturating_add(ATTEMPT), &waiter),
			Action::Abandon
		));
		assert!(matches!(
			machine.poll(started.saturating_add(ATTEMPT), &waiter),
			Action::Dial(_)
		));
		machine.failed(started.saturating_add(ATTEMPT), TestError::Dial, Verdict::Retry);
		match machine.poll(started.saturating_add(ATTEMPT), &waiter) {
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
		Reconnect::<Url, TestError>::new(Config::default(), Vec::new(), Instant::now()),
		Err(ConfigError::Empty)
	));
	let mut config = Config::default();
	config.backoff.healthy = Duration::ZERO;
	assert!(matches!(
		Reconnect::<Url, TestError>::new(config, vec![url("tcp://peer:1/")], Instant::now()),
		Err(ConfigError::Healthy)
	));
}

/// Each knob turns off one way: no wait, no cap, no growth. None of them touches the
/// healthy bar, which is what keeps an immediate close a failed attempt.
#[test]
fn each_pacing_knob_turns_off() {
	let defaults = Backoff::default();

	let pacing = Pacing::new(&Backoff {
		initial: Duration::ZERO,
		..defaults
	});
	assert_eq!(pacing.initial, Duration::ZERO);
	assert_eq!(pacing.next(pacing.initial), Duration::ZERO, "zero initial never waits");
	assert_eq!(pacing.healthy, defaults.healthy);

	let pacing = Pacing::new(&Backoff { max: None, ..defaults });
	assert_eq!(pacing.max, None);
	let mut delay = pacing.initial;
	for _ in 0..10 {
		delay = pacing.next(delay);
	}
	assert_eq!(delay, defaults.initial * 1024, "no max leaves the delay uncapped");
	assert_eq!(pacing.settled(), defaults.healthy);

	// Zero is a real cap, not "uncapped": every redial goes at once.
	let pacing = Pacing::new(&Backoff {
		max: Some(Duration::ZERO),
		..defaults
	});
	assert_eq!(pacing.initial, Duration::ZERO);
	assert_eq!(pacing.next(defaults.initial), Duration::ZERO, "zero max never waits");

	let pacing = Pacing::new(&Backoff {
		multiplier: 0,
		..defaults
	});
	assert_eq!(
		pacing.next(pacing.initial),
		pacing.initial,
		"zero multiplier never grows"
	);

	// A cap below the first delay caps it too.
	let pacing = Pacing::new(&Backoff {
		max: Some(defaults.initial / 2),
		..defaults
	});
	assert_eq!(pacing.initial, defaults.initial / 2);
}

/// A sane config is left alone: the delay doubles up to the cap and stays there.
#[test]
fn pacing_grows_to_the_cap() {
	let pacing = Pacing::new(&Backoff {
		initial: Duration::from_millis(100),
		multiplier: 2,
		max: Some(Duration::from_millis(400)),
		..Default::default()
	});

	assert_eq!(pacing.initial, Duration::from_millis(100));
	assert_eq!(pacing.settled(), Duration::from_millis(400));
	assert_eq!(pacing.next(Duration::from_millis(100)), Duration::from_millis(200));
	assert_eq!(pacing.next(Duration::from_millis(200)), Duration::from_millis(400));
	assert_eq!(pacing.next(Duration::from_millis(400)), Duration::from_millis(400));
}

/// What [`answer`] does with one dial, given how many came before it.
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

/// Answer each of `dials` by `reply`, recording every dial's failure, until the policy ends.
fn answer(
	dials: &Dials<TestError>,
	mut reply: impl FnMut(usize) -> Reply + Send + 'static,
) -> std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>> {
	let failures = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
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

/// Dials fail fast like fixed tokens until a session is established: a peer never reached, or
/// one that refuses the first session, ends the policy with that error and closes the queue.
#[kio::test]
async fn dials_fail_fast_until_established() {
	let peer = url("tcp://peer:1/");
	let dials = Dials::new();
	let failures = answer(&dials, |_| Reply::Sign);
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now())
		.unwrap()
		.with_dials(dials.clone());
	let mut run = Run::default();
	let ended = drive(
		&mut machine,
		&[(peer.clone(), Peer::Fail(Verdict::Retry))],
		&mut run,
		|_| false,
	)
	.await;
	assert!(matches!(ended, Some(Err(TestError::Dial))), "{ended:?}");
	assert_eq!(run.tokens, [Some("sig-1".into())]);
	assert_eq!(*failures.lock().unwrap(), [None]);
	assert!(dials.next().await.is_none(), "the ended policy left its queue open");

	let dials = Dials::new();
	answer(&dials, |_| Reply::Sign);
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now())
		.unwrap()
		.with_dials(dials);
	let mut run = Run::default();
	drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	run.servers
		.remove(0)
		.abort(Error::Stream(crate::StreamError::Unauthorized));
	let ended = drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |_| false).await;
	assert!(matches!(ended, Some(Err(_))), "{ended:?}");
	assert_eq!(run.tokens, [Some("sig-1".into())], "redialed a refused first session");
}

/// Once established, dials retry a peer no longer reached on the backoff: each dial carries
/// its own answer and the last one's failure, until the caller fails one.
#[kio::test]
async fn established_dials_retry_until_one_fails() {
	let peer = url("tcp://peer:1/");
	let dials = Dials::new();
	let failures = answer(&dials, |n| if n < 4 { Reply::Sign } else { Reply::Fail });
	let started = kio::clock::now();
	let mut machine = established(
		Reconnect::new(config(INITIAL, None), vec![peer.clone()], started)
			.unwrap()
			.with_dials(dials),
	);
	let mut run = Run::default();

	let ended = drive(&mut machine, &[(peer, Peer::Fail(Verdict::Retry))], &mut run, |_| false).await;
	assert!(matches!(ended, Some(Err(TestError::GaveUp))), "{ended:?}");
	assert_eq!(
		run.tokens,
		[Some("sig-1".into()), Some("sig-2".into()), Some("sig-3".into())]
	);
	assert_eq!(
		*failures.lock().unwrap(),
		[
			None,
			Some("dial failed".into()),
			Some("dial failed".into()),
			Some("dial failed".into())
		]
	);
	assert_eq!(run.events, ["retrying", "retrying", "retrying"]);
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
	let peer = url("tcp://peer:1/");
	let dials = Dials::new();
	let failures = answer(&dials, |_| Reply::Sign);
	let mut machine = established(
		Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now())
			.unwrap()
			.with_dials(dials),
	);
	let mut run = Run::default();

	drive(&mut machine, &[(peer.clone(), Peer::Withhold)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	run.servers
		.remove(0)
		.abort(Error::Stream(crate::StreamError::Unauthorized));
	drive(&mut machine, &[(peer.clone(), Peer::Serve)], &mut run, |run| {
		run.events.contains(&"established")
	})
	.await;
	run.servers[0].goaway(goaway::Goaway::new()).unwrap();
	drive(&mut machine, &[(peer, Peer::Serve)], &mut run, |run| {
		run.accepts.len() == 3
	})
	.await;

	let failures = failures.lock().unwrap();
	assert_eq!(failures.len(), 3);
	assert!(failures[0].is_none());
	assert!(failures[1].is_some(), "the refusal was not reported");
	assert!(
		failures[2].is_none(),
		"a handover reported a failure: {:?}",
		failures[2]
	);
	assert_eq!(
		run.tokens,
		[Some("sig-1".into()), Some("sig-2".into()), Some("sig-3".into())]
	);
}

/// Dials serve one policy: another given them ends at once, leaving them to the first.
#[kio::test]
async fn dials_serve_one_policy() {
	let peer = url("tcp://peer:1/");
	let dials = Dials::new();
	let now = kio::clock::now();
	let mut first = Reconnect::new(config(INITIAL, None), vec![peer.clone()], now)
		.unwrap()
		.with_dials(dials.clone());
	let mut second = Reconnect::new(config(INITIAL, None), vec![peer.clone()], now)
		.unwrap()
		.with_dials(dials.clone());
	let ended = drive(&mut second, &[], &mut Run::default(), |_| false).await;
	assert!(
		matches!(ended, Some(Err(TestError::Policy(Failure::Taken)))),
		"{ended:?}"
	);
	drop(second);

	answer(&dials, |_| Reply::Sign);
	let mut run = Run::default();
	drive(&mut first, &[(peer, Peer::Serve)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	assert_eq!(run.tokens, [Some("sig-1".into())]);
}

/// Dials a policy replaced end as if it had, so their answerer stops.
#[kio::test]
async fn replaced_dials_end() {
	let replaced = Dials::<TestError>::new();
	let _policy =
		Reconnect::<Url, TestError>::new(config(INITIAL, None), vec![url("tcp://peer:1/")], kio::clock::now())
			.unwrap()
			.with_dials(replaced.clone())
			.with_dials(Dials::new());
	assert!(replaced.next().await.is_none());
}

/// Once established, a dial left unanswered spends the connect timeout, failing as a slow dial
/// does, and the next dial reports it; one dropped unanswered ends the policy.
#[kio::test]
async fn an_unanswered_dial_times_out_and_a_dropped_one_ends_the_policy() {
	const TIMEOUT: Duration = Duration::from_secs(1);
	let peer = url("tcp://peer:1/");
	let dials = Dials::new();
	let failures = answer(&dials, |n| match n {
		1 => Reply::Hold,
		2 => Reply::Sign,
		_ => Reply::Drop,
	});
	let mut config = config(INITIAL, None);
	config.timeout = Some(TIMEOUT);
	let started = kio::clock::now();
	let mut machine = established(
		Reconnect::new(config, vec![peer.clone()], started)
			.unwrap()
			.with_dials(dials),
	);
	let mut run = Run::default();

	drive(&mut machine, &[(peer.clone(), Peer::Close)], &mut run, |run| {
		!run.accepts.is_empty()
	})
	.await;
	assert!(
		kio::clock::now() - started >= TIMEOUT,
		"the held dial did not spend the timeout"
	);
	assert_eq!(run.tokens, [Some("sig-2".into())]);
	let ended = drive(&mut machine, &[(peer, Peer::Close)], &mut run, |_| false).await;
	assert!(
		matches!(ended, Some(Err(TestError::Policy(Failure::Unanswered)))),
		"{ended:?}"
	);
	let failures = failures.lock().unwrap();
	assert_eq!(
		failures[1].as_deref(),
		Some(Failure::Timeout(TIMEOUT).to_string().as_str())
	);
}

/// A dial a signer answered presents its proof once, in SETUP: its moq-transport requests
/// carry no token, so a decider admitting a proof once never sees it again, and a token change
/// brings none, nor does a `jwt` its URL holds. A held token rides them instead.
#[kio::test]
async fn a_signed_dial_carries_no_token_on_its_requests() {
	let version: crate::Version = "moq-transport-18".parse().unwrap();
	for (signed, peer) in [
		(true, "tcp://peer:1/"),
		(true, "tcp://peer:1/?jwt=url"),
		(false, "tcp://peer:1/"),
	] {
		let mut machine = Reconnect::new(config(INITIAL, None), vec![url(peer)], kio::clock::now()).unwrap();
		machine = match signed {
			true => {
				let dials = Dials::new();
				answer(&dials, |_| Reply::Sign);
				machine.with_dials(dials)
			}
			false => machine.with_tokens(auth::Tokens::new(vec!["held".parse().unwrap()])),
		};
		let tokens = machine.core.io.tokens.clone().expect("tokens");
		let Action::Dial(attempt) = next(&mut machine).await else {
			panic!("signed={signed}: no dial");
		};
		let dial = attempt.client(&crate::Client::new().with_versions(version.into()));
		let (client, server) = crate::transport::memory::pair({
			let mut config = crate::transport::memory::Config::default();
			config.protocol = Some(version.alpn().to_string());
			config
		});
		let serve = crate::Server::new().with_versions(version.into());
		let (session, _server) = futures::join!(
			async {
				let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
				drop(kio::clock::sim::spawn(crate::clock::run(driver)));
				session
			},
			async {
				let handshake = serve.handshake(kio::clock::now(), server).await.unwrap();
				let (session, driver) = handshake.ok().await.unwrap();
				drop(kio::clock::sim::spawn(crate::clock::run(driver)));
				session
			},
		);
		let carried = |session: &Session| session.tokens().carried(&mut 0).map(|token| token.value);
		match signed {
			true => assert_eq!(carried(&session), None, "{peer}: a signed dial carries a token"),
			false => assert_eq!(carried(&session), Some(b"held".to_vec())),
		}
		tokens.set(vec!["changed".parse().unwrap()]);
		match signed {
			true => assert_eq!(
				carried(&session),
				None,
				"a token change reached a signed dial's requests"
			),
			false => assert_eq!(carried(&session), Some(b"changed".to_vec())),
		}
	}
}

#[kio::test]
async fn direct_url_ignores_tokens_and_leaves_dials_unclaimed() {
	let dials = Dials::<TestError>::new();
	let mut policy = Reconnect::direct(Config::default(), vec![url("tcp://peer:1/")], kio::clock::now())
		.unwrap()
		.with_tokens(auth::Tokens::new(vec!["held".parse().unwrap()]))
		.with_dials(dials.clone());

	assert!(dials.claim());
	assert!(matches!(next(&mut policy).await, Action::Dial(a) if a.auth.is_none()));
}

#[kio::test]
async fn direct_walk_fails_fast_by_default() {
	let mut policy = Reconnect::<_, TestError>::direct(Config::default(), vec![1, 2], kio::clock::now()).unwrap();
	for target in [1, 2] {
		assert!(matches!(next(&mut policy).await, Action::Dial(a) if *a.target() == target));
		policy.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	}
	assert!(matches!(next(&mut policy).await, Action::Done(Err(_))));
}

#[kio::test]
async fn direct_restart_ignores_redirect_and_fallback() {
	let mut policy = Reconnect::<_, TestError>::direct(Config::default(), vec![1], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut policy).await, Action::Dial(_)));
	let (client, server) = handshake().await;
	policy.connected(kio::clock::now(), client);
	policy.fallback(kio::clock::now());
	assert!(matches!(next_any(&mut policy).await, Action::Established(_)));
	assert!(matches!(
		policy.poll(kio::clock::now(), &kio::Waiter::noop()),
		Action::Wait(None)
	));
	server
		.goaway(goaway::Goaway::redirect("https://other.example/"))
		.unwrap();
	assert!(matches!(next(&mut policy).await, Action::Migrating));
	assert!(matches!(next(&mut policy).await, Action::Dial(a) if *a.target() == 1));
}

#[kio::test]
async fn url_targets_can_retry_from_startup() {
	let mut policy = Reconnect::<_, TestError>::new(Config::default(), vec![url("https://peer/")], kio::clock::now())
		.unwrap()
		.with_retry_from_startup(true);
	assert!(matches!(next(&mut policy).await, Action::Dial(_)));
	policy.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	assert!(matches!(next(&mut policy).await, Action::Retrying(_)));
	assert!(matches!(next(&mut policy).await, Action::Dial(_)));
}

#[kio::test]
async fn an_unanswered_session_cannot_renew_the_startup_retry_window() {
	let window = Backoff::default().healthy;
	let mut policy = Reconnect::<_, TestError>::direct(config(INITIAL, Some(window)), vec![()], kio::clock::now())
		.unwrap()
		.with_retry_from_startup(true);
	assert!(matches!(next(&mut policy).await, Action::Dial(_)));
	let (client, server, _requests) = handshake_with(version(), true).await;
	policy.connected(kio::clock::now(), client);
	kio::clock::sleep(window * 2).await;
	server.abort(Error::Closed);
	assert!(matches!(next_any(&mut policy).await, Action::Offline(Some(_))));
	assert!(matches!(next_any(&mut policy).await, Action::Done(Err(_))));
}

#[kio::test]
async fn signing_disables_set_in_either_builder_order() {
	for first in [true, false] {
		let set = auth::Tokens::new(Vec::new());
		let machine =
			Reconnect::<Url, TestError>::new(config(INITIAL, None), vec![url("tcp://peer:1/")], kio::clock::now())
				.unwrap();
		let dials = Dials::new();
		let _policy = if first {
			machine.with_dials(dials).with_tokens(set.clone())
		} else {
			machine.with_tokens(set.clone()).with_dials(dials)
		};
		set.set(vec!["ignored".parse().unwrap()]);
		assert!(matches!(set.poll_answered(&kio::Waiter::noop()), Poll::Ready(Ok(()))));
	}
}

#[kio::test]
async fn a_signed_attempt_waits_for_its_own_auth_streams() {
	let dials = Dials::<TestError>::new();
	let set = auth::Tokens::new(Vec::new());
	let mut machine = Reconnect::new(
		config(INITIAL, None),
		vec![url("tcp://peer:1/?jwt=relay")],
		kio::clock::now(),
	)
	.unwrap()
	.with_tokens(set.clone())
	.with_dials(dials.clone());
	let extra = "extra".parse().unwrap();
	let watch = set.watch(&extra);
	let (action, ()) = futures::join!(next(&mut machine), async {
		dials.next().await.unwrap().present(vec![extra]);
	});
	let Action::Dial(attempt) = action else {
		panic!("no signed dial")
	};
	let (session, _server, requests) = handshake_client(attempt.client(&crate::Client::new()), version(), true).await;
	machine.connected(kio::clock::now(), session);
	let mut requests = requests.unwrap();
	let mut grants = Vec::new();
	for _ in 0..2 {
		let request = kio::wait(|waiter| requests.poll_next(waiter)).await.unwrap();
		if !request.token().is_empty() {
			assert_eq!(request.token().as_ref(), b"extra");
			assert!(set.poll_answered(&kio::Waiter::noop()).is_pending());
		}
		grants.push(request.accept(auth::Grant::all()));
	}
	set.answered().await.unwrap();
	assert_eq!(watch.peek().grant, Some(auth::Grant::moq()));
}

/// A live millisecond track at `bcast/video`, announced behind its own origin.
struct Feed {
	publisher: crate::origin::Producer,
	_route: crate::origin::Route,
	/// How many single-frame groups the writer wrote, each frame carrying its number.
	written: std::sync::Arc<std::sync::atomic::AtomicU64>,
	/// Set to stop the writer, which keeps the track open.
	stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Feed {
	/// Announce the track, writing nothing yet.
	fn new() -> (Self, crate::track::Producer) {
		use crate::model::ProduceTest;
		let publisher = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let route = publisher.route("bcast", crate::origin::RouteOptions::hidden()).unwrap();
		let track = route
			.broadcast()
			.create_track(
				"video",
				crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
			)
			.unwrap();
		route.announce().unwrap();
		let feed = Self {
			publisher,
			_route: route,
			written: Default::default(),
			stopped: Default::default(),
		};
		(feed, track)
	}

	/// Write a group every 100 ms until [`stop`](Self::stop).
	fn write(&mut self, track: crate::track::Producer) {
		let (written, stopped) = (self.written.clone(), self.stopped.clone());
		drop(kio::clock::sim::spawn(async move {
			while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
				let n = written.load(std::sync::atomic::Ordering::Relaxed);
				// A group's key is its first frame's timestamp.
				let at = crate::Timestamp::from_millis(n).unwrap();
				let group = track.append_group(Frame::new(at, n.to_string().into_bytes())).unwrap();
				group.finish().unwrap();
				written.store(n + 1, std::sync::atomic::Ordering::Relaxed);
				kio::clock::sleep(Duration::from_millis(100)).await;
			}
			// Held open, so its readers see no end.
			std::future::pending::<()>().await;
			drop(track);
		}));
	}

	/// Stop writing, returning how many groups were written.
	fn stop(&mut self) -> u64 {
		self.stopped.store(true, std::sync::atomic::Ordering::Relaxed);
		self.written.load(std::sync::atomic::Ordering::Relaxed)
	}
}

/// A lite-07 session pair over memory: the client feeds `subscriber` with what the server's
/// `publisher` serves. Every client session names the same peer node, as each session of one
/// `moq_tokio::Connection` does.
async fn link(subscriber: &crate::origin::Producer, publisher: &crate::origin::Producer) -> (Session, Session) {
	let dial = crate::Client::new().with_subscriber(subscriber.clone());
	let serve = crate::Server::new().with_publisher(publisher.consume());
	join(dial, serve).await
}

/// [`link`] the other way: the server feeds `subscriber` with what the client's `publisher`
/// serves.
async fn link_publishing(
	subscriber: &crate::origin::Producer,
	publisher: &crate::origin::Producer,
) -> (Session, Session) {
	let dial = crate::Client::new().with_publisher(publisher.consume());
	let serve = crate::Server::new().with_subscriber(subscriber.clone());
	join(dial, serve).await
}

async fn join(dial: crate::Client, serve: crate::Server) -> (Session, Session) {
	let mut config = crate::transport::memory::Config::default();
	config.protocol = Some(version().alpn().to_string());
	config.latency = Duration::from_millis(50);
	let (client, server) = crate::transport::memory::pair(config);
	let dial = dial
		.with_versions(version().into())
		.with_peer_node(crate::NodeId::TEST_PEER);
	let serve = serve.with_versions(version().into());
	futures::join!(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(kio::clock::now(), server).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
	)
}

/// Every frame a subscription delivers, by the number it carries, or the error ending it.
fn read(mut sub: crate::track::Subscriber) -> std::sync::Arc<std::sync::Mutex<Vec<Result<u64, String>>>> {
	let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let out = frames.clone();
	drop(kio::clock::sim::spawn(async move {
		loop {
			let mut group = match sub.recv_group().await {
				Ok(Some(group)) => group,
				Ok(None) => return,
				Err(err) => return out.lock().unwrap().push(Err(format!("track: {err}"))),
			};
			loop {
				match group.read_frame().await {
					Ok(Some(frame)) => {
						let n = String::from_utf8_lossy(&frame.payload).parse().unwrap();
						out.lock().unwrap().push(Ok(n));
					}
					Ok(None) => break,
					Err(err) => return out.lock().unwrap().push(Err(format!("frame: {err}"))),
				}
			}
		}
	}));
	frames
}

/// How a test leaves its first session.
#[derive(Clone, Copy, Debug)]
enum Leave {
	/// [`Reconnect::handover`].
	Handover,
	/// A probe of the preferred transport gets through while the session runs on a fallback.
	Fallback,
}

/// Which end of the session reads the track the other publishes.
#[derive(Clone, Copy, Debug)]
enum Reader {
	Client,
	Peer,
}

/// A subscription through a session that leaves, by `leave`, reads every frame of a live
/// lite-07 track across the move, however long the successor's handshake takes: the
/// predecessor serves with no deadline until the successor is established, the reader moves
/// to the successor's route at a group boundary, and the predecessor, idle then, closes long
/// before its handover ends instead of being aborted at it with `GoawayTimeout`.
async fn a_live_subscription_carries_across(leave: Leave, reader: Reader) {
	use crate::model::ProduceTest;
	let connect = async |subscriber: &_, publisher: &_| match reader {
		Reader::Client => link(subscriber, publisher).await,
		Reader::Peer => link_publishing(subscriber, publisher).await,
	};
	let (mut feed, track) = Feed::new();
	let subscriber = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	let peer = url("https://peer:1/");
	let config = Config::default();
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();

	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (first, _first_server) = connect(&subscriber, &feed.publisher).await;
	machine.connected(kio::clock::now(), first.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	if let Leave::Fallback = leave {
		machine.fallback(kio::clock::now());
	}

	feed.write(track);
	let remote = subscriber
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.expect("the broadcast resolves")
		.unwrap();
	let frames = read(remote.track("video").unwrap().subscribe(None).await.unwrap());

	match leave {
		Leave::Handover => {
			kio::clock::sleep(Duration::from_secs(2)).await;
			machine.handover();
			assert!(matches!(next_any(&mut machine).await, Action::Migrating));
			assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
		}
		Leave::Fallback => {
			probe(&mut machine).await;
			assert!(machine.probed(kio::clock::now(), Ok(())));
			assert!(matches!(next_any(&mut machine).await, Action::Migrating));
		}
	}
	// A handshake slower than the whole handover, as QUIC on a loaded host.
	kio::clock::sleep(config.goaway.handover + Duration::from_secs(2)).await;
	assert!(
		matches!(machine.poll(kio::clock::now(), &kio::Waiter::noop()), Action::Wait(_)),
		"the predecessor gave up on a successor still connecting"
	);
	let (predecessor, _) = machine.predecessor().expect("the predecessor still serves");
	assert!(predecessor.poll_closed(&kio::Waiter::noop()).is_pending());
	let (second, _second_server) = connect(&subscriber, &feed.publisher).await;
	machine.connected(kio::clock::now(), second.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	let established = kio::clock::now();

	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Retired), "{action:?}");
	assert!(
		kio::clock::now() < established.saturating_add(config.goaway.handover),
		"the predecessor held its reader until the handover ended"
	);
	assert!(first.poll_closed(&kio::Waiter::noop()).is_ready());
	assert!(second.poll_closed(&kio::Waiter::noop()).is_pending());

	// The reader carries on over the successor alone.
	kio::clock::sleep(Duration::from_secs(1)).await;
	let written = feed.stop();
	// The last group's delivery, which the sessions' own timers never let the runtime idle for.
	kio::clock::sleep(Duration::from_millis(100)).await;
	let frames = frames.lock().unwrap().clone();
	let frames: Vec<u64> = frames
		.iter()
		.cloned()
		.collect::<Result<_, _>>()
		.unwrap_or_else(|err| panic!("the subscription failed: {err} after {frames:?}"));
	let first = *frames.first().expect("frames were read");
	assert_eq!(
		frames,
		(first..written).collect::<Vec<_>>(),
		"a frame was lost or repeated across the move"
	);
}

/// [`Reconnect::handover`] carries a live subscription onto the successor.
#[kio::test]
async fn a_handover_keeps_every_frame_of_a_live_track() {
	a_live_subscription_carries_across(Leave::Handover, Reader::Client).await;
}

/// So does a peer's subscription to what the leaving connection publishes.
#[kio::test]
async fn a_handover_keeps_every_frame_a_peer_reads() {
	a_live_subscription_carries_across(Leave::Handover, Reader::Peer).await;
}

/// Leaving the WebSocket fallback for QUIC carries a live subscription onto the preferred
/// session rather than aborting it with `GoawayTimeout` at the handover's end.
#[kio::test]
async fn leaving_the_fallback_keeps_a_live_subscription() {
	a_live_subscription_carries_across(Leave::Fallback, Reader::Client).await;
}

/// So does a peer's subscription to what the leaving connection publishes.
#[kio::test]
async fn leaving_the_fallback_keeps_a_peer_reading() {
	a_live_subscription_carries_across(Leave::Fallback, Reader::Peer).await;
}

/// A broadcast both sessions announce, which nobody subscribes to, never reads as gone across
/// a migration: the idle predecessor closes only once the successor has synced its peer's
/// announcements, so the successor's route is in before the predecessor's goes.
#[kio::test]
async fn a_broadcast_announced_on_both_sessions_shows_no_end_across_a_migration() {
	use crate::model::ProduceTest;
	let (feed, _track) = Feed::new();
	let subscriber = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	// Watched, so each client session asks its peer about the scope, and read as each change
	// lands, so none is folded into a later one.
	let mut routes = subscriber.consume().routes();
	let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let seen = events.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(event) = routes.next().await {
			seen.lock()
				.unwrap()
				.push((event.announce.prefix.to_string(), event.kind));
		}
	}));
	let peer = url("https://peer:1/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(Config::default(), vec![peer], kio::clock::now()).unwrap();

	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (first, _first_server) = link(&subscriber, &feed.publisher).await;
	machine.connected(kio::clock::now(), first);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(
		*events.lock().unwrap(),
		[("bcast".to_string(), crate::origin::RouteKind::Start)]
	);

	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	let (second, _second_server) = link(&subscriber, &feed.publisher).await;
	machine.connected(kio::clock::now(), second.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Retired), "{action:?}");

	kio::clock::sleep(Duration::from_secs(1)).await;
	let events = events.lock().unwrap().clone();
	assert!(
		!events
			.iter()
			.any(|(_, kind)| matches!(kind, crate::origin::RouteKind::End | crate::origin::RouteKind::Offline)),
		"the broadcast read as gone across the migration: {events:?}"
	);
}

/// A grant to subscribe beneath `path` alone.
fn subscribing(path: &str) -> auth::Grant {
	let mut grant = auth::Grant::default();
	grant.subscribe = [crate::Prefix::try_from(path).unwrap()].into_iter().collect();
	grant
}

/// [`link`] with `auth`'s tokens on the client, each granting the path it names. The server leaves
/// `withheld` unanswered until its sender gives it a turn.
async fn link_tokens(
	subscriber: &crate::origin::Producer,
	publisher: &crate::origin::Producer,
	auth: &auth::Handle,
	withheld: Option<(&'static str, futures::channel::oneshot::Receiver<()>)>,
) -> (Session, Session) {
	let mut config = crate::transport::memory::Config::default();
	config.protocol = Some(version().alpn().to_string());
	let (client, server) = crate::transport::memory::pair(config);
	let dial = crate::Client::new()
		.with_subscriber(subscriber.clone())
		.with_auth(auth.clone())
		.with_versions(version().into())
		.with_peer_node(crate::NodeId::TEST_PEER);
	let serve = crate::Server::new()
		.with_publisher(publisher.consume())
		.with_versions(version().into());
	futures::join!(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			session
		},
		async {
			let mut handshake = serve.handshake(kio::clock::now(), server).await.unwrap();
			let mut requests = handshake.requests();
			let (session, driver) = handshake.ok().await.unwrap();
			drop(kio::clock::sim::spawn(crate::clock::run(driver)));
			drop(kio::clock::sim::spawn(async move {
				let mut issued = Vec::new();
				let mut withheld = withheld;
				let mut held = None;
				while let Some(request) = kio::wait(|waiter| requests.poll_next(waiter)).await {
					let token = String::from_utf8(request.token().to_vec()).unwrap();
					if withheld.as_ref().is_some_and(|(name, _)| *name == token) {
						held = Some(request);
					} else if token.is_empty() {
						issued.push(request.accept(auth::Grant::default()));
					} else {
						issued.push(request.accept(subscribing(&token)));
					}
					// The connection's own credential and one token each: the rest are answered.
					if issued.len() == 2
						&& let (Some(request), Some((name, turn))) = (held.take(), withheld.take())
					{
						turn.await.unwrap();
						issued.push(request.accept(subscribing(name)));
					}
				}
			}));
			session
		},
	)
}

/// A successor holds nothing of a token its peer has yet to answer, so the idle predecessor
/// serves until every token is answered and what they grant is in, and no broadcast reads as gone.
#[kio::test]
async fn a_predecessor_stays_until_its_successors_every_token_is_answered() {
	use crate::model::ProduceTest;
	let publisher = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _routes =
		["room/a/cam", "room/b/cam"].map(|path| publisher.route(path, crate::origin::RouteOptions::default()).unwrap());
	let subscriber = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	let mut routes = subscriber.consume().routes();
	let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let seen = events.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(event) = routes.next().await {
			seen.lock()
				.unwrap()
				.push((event.announce.prefix.to_string(), event.kind));
		}
	}));
	let auth = auth::Handle::new();
	let _tokens = ["room/a", "room/b"].map(|token| auth.add(token.as_bytes()).unwrap());
	let peer = url("https://peer:1/");
	let config = Config::default();
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();

	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (first, _first_server) = link_tokens(&subscriber, &publisher, &auth, None).await;
	machine.connected(kio::clock::now(), first.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	kio::clock::sleep(Duration::from_secs(2)).await;
	assert_eq!(events.lock().unwrap().len(), 2, "{events:?}");

	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	let (answer, turn) = futures::channel::oneshot::channel();
	let (second, _second_server) = link_tokens(&subscriber, &publisher, &auth, Some(("room/b", turn))).await;
	machine.connected(kio::clock::now(), second);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	for _ in 0..5 {
		kio::clock::sleep(Duration::from_secs(1)).await;
		let action = machine.poll(kio::clock::now(), &kio::Waiter::noop());
		assert!(matches!(action, Action::Wait(_)), "{action:?}");
	}
	assert!(first.poll_closed(&kio::Waiter::noop()).is_pending());

	let answered = kio::clock::now();
	answer.send(()).unwrap();
	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Retired), "{action:?}");
	assert!(kio::clock::now().saturating_duration_since(answered) < Duration::from_secs(1));

	kio::clock::sleep(Duration::from_secs(1)).await;
	let events = events.lock().unwrap().clone();
	assert!(
		!events
			.iter()
			.any(|(_, kind)| matches!(kind, crate::origin::RouteKind::End | crate::origin::RouteKind::Offline)),
		"a broadcast read as gone across the handover: {events:?}"
	);
}

/// A policy polled again only past the window its replacement closed within still hands serving
/// back to the predecessor, since the window runs only while a replacement serves.
#[kio::test]
async fn a_late_poll_past_the_window_keeps_the_predecessor_of_a_closed_replacement() {
	let peer = url("https://peer:1/");
	let config = Config::default();
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (busy, _busy_server, _held) = busy_handshake().await;
	machine.connected(kio::clock::now(), busy.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));

	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	let (replacement, replacement_server) = handshake().await;
	machine.connected(kio::clock::now(), replacement.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	drop(replacement_server);
	replacement.closed().await;
	kio::clock::sleep(config.goaway.handover * 2).await;

	let action = next(&mut machine).await;
	assert!(matches!(action, Action::Migrating), "{action:?}");
	assert!(busy.poll_closed(&kio::Waiter::noop()).is_pending());
}

/// A predecessor still carrying a reader its successor cannot take serves it until the
/// handover ends, counted from the successor's establishment, and a handover asked for
/// meanwhile waits for it, so one successor is dialed at a time.
#[kio::test]
async fn a_busy_predecessor_serves_until_the_cap_and_holds_the_next_handover() {
	let peer = url("https://peer:1/");
	let config = Config::default();
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (busy, _busy_server, _held) = busy_handshake().await;
	machine.connected(kio::clock::now(), busy.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));

	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	// The successor's peer serves nothing, so the reader stays on the predecessor.
	let (successor, _successor_server) = handshake().await;
	machine.connected(kio::clock::now(), successor);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	let established = kio::clock::now();
	let (_, deadline) = machine.predecessor().unwrap();
	assert_eq!(deadline, established.saturating_add(config.goaway.handover));

	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Retired), "{action:?}");
	assert_eq!(kio::clock::now(), established.saturating_add(config.goaway.handover));
	busy.closed().await;
	// The held handover follows at once.
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	assert_eq!(kio::clock::now(), established.saturating_add(config.goaway.handover));
}

/// Calls during a dial coalesce into one handover once its session is established, and a
/// session younger than the healthy bar is handed over only after the backoff's delay, which
/// escalates while sessions stay young and resets once one is healthy.
#[kio::test]
async fn handovers_coalesce_and_are_paced() {
	let peer = url("https://peer:1/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(config(INITIAL, None), vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	machine.handover();
	machine.handover();

	let mut delay = INITIAL;
	let mut sessions = Vec::new();
	for _ in 0..3 {
		let (client, server) = handshake().await;
		sessions.push(server);
		machine.connected(kio::clock::now(), client);
		assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
		// The calls made during the dial hand over once, now, or once the idle predecessor
		// this session replaced has gone.
		let action = match next_any(&mut machine).await {
			Action::Retired => next_any(&mut machine).await,
			action => action,
		};
		assert!(matches!(action, Action::Migrating), "{action:?}");
		let left = kio::clock::now();
		// Young, so the successor's dial waits out the backoff.
		let mut retired = false;
		let action = loop {
			match next_any(&mut machine).await {
				Action::Retired => retired = true,
				action => break action,
			}
		};
		assert!(matches!(action, Action::Dial(_)), "{action:?}");
		let waited = kio::clock::now() - left;
		assert!(
			waited >= delay / 4 && waited <= delay,
			"waited {waited:?}, outside the jittered {delay:?}"
		);
		assert!(!retired, "the predecessor retired with no successor serving");
		delay = (delay * 2).min(MAX);
		// Again during this dial.
		machine.handover();
		machine.handover();
	}

	// The calls during the last dial hand over once more, and a healthy session at once.
	let (client, server) = handshake().await;
	sessions.push(server);
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	assert!(matches!(next_any(&mut machine).await, Action::Retired));
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	let (client, server) = handshake().await;
	sessions.push(server);
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	assert!(matches!(next_any(&mut machine).await, Action::Retired));
	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	let asked = kio::clock::now();
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	assert_eq!(kio::clock::now(), asked, "a healthy session waited to hand over");
	let (client, server) = handshake().await;
	sessions.push(server);
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	assert!(matches!(next_any(&mut machine).await, Action::Retired));
	assert!(
		kio::clock::timeout(Duration::from_secs(60), next_any(&mut machine))
			.await
			.is_err(),
		"a coalesced call handed over again"
	);
}

/// A handover asked while the peer's GOAWAY waits unread yields to it, as a probe does, so a
/// redirect the policy refuses still ends it rather than being dropped behind the handover.
#[kio::test]
async fn a_handover_yields_to_a_pending_peer_goaway() {
	let peer = url("moqt://relay.example:4443/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(Config::default(), vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	server
		.goaway(goaway::Goaway::redirect("moqt://elsewhere.example/"))
		.expect("the peer sends a GOAWAY");
	kio::clock::sim::idle().await;
	machine.handover();
	let action = next_any(&mut machine).await;
	assert!(
		matches!(action, Action::Done(Err(TestError::Policy(Failure::Refused(_))))),
		"{action:?}"
	);
}

/// With neither a session nor a dial, or when connecting once, a handover does nothing: the
/// next dial takes the latest tokens anyway.
#[kio::test]
async fn a_handover_with_nothing_to_hand_over_does_nothing() {
	// Before the first dial.
	let peer = url("https://peer:1/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(config(INITIAL, None), vec![peer.clone()], kio::clock::now()).unwrap();
	machine.handover();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	assert!(
		kio::clock::timeout(Duration::from_secs(60), next_any(&mut machine))
			.await
			.is_err(),
		"a call before the first dial handed over"
	);

	// While backing off.
	drop(server);
	assert!(matches!(next(&mut machine).await, Action::Offline(Some(_))));
	assert!(matches!(machine.core.phase, Phase::Backoff { .. }));
	machine.handover();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, _server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	assert!(
		kio::clock::timeout(Duration::from_secs(60), next_any(&mut machine))
			.await
			.is_err(),
		"a call while backing off handed over"
	);

	// Connecting once.
	let mut config = config(INITIAL, None);
	config.once = true;
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	machine.handover();
	let (client, _server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(
		kio::clock::timeout(Duration::from_secs(60), next_any(&mut machine))
			.await
			.is_err(),
		"a one-shot policy handed over"
	);
}

/// A handover presents fresh tokens through [`Dials`], and its successor's failed dials retry
/// on the backoff while the predecessor serves with no deadline, until one connects.
#[kio::test]
async fn a_handover_signs_its_successor_and_retries_while_the_predecessor_serves() {
	let peer = url("tcp://peer:1/");
	let dials = Dials::new();
	let failures = answer(&dials, |_| Reply::Sign);
	let mut machine = Reconnect::new(config(INITIAL, None), vec![peer], kio::clock::now())
		.unwrap()
		.with_dials(dials);
	let Action::Dial(attempt) = next(&mut machine).await else {
		panic!("expected a dial");
	};
	assert_eq!(attempt.token.as_deref(), Some("sig-1"));
	let (client, _server) = handshake().await;
	machine.connected(kio::clock::now(), client.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));

	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	let Action::Dial(attempt) = next_any(&mut machine).await else {
		panic!("expected the successor's dial");
	};
	assert_eq!(
		attempt.token.as_deref(),
		Some("sig-2"),
		"the successor reused the old tokens"
	);
	for _ in 0..4 {
		machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
		assert!(matches!(next_any(&mut machine).await, Action::Retrying(_)));
		assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	}
	assert!(machine.predecessor().is_some(), "the predecessor still serves");
	assert!(client.poll_closed(&kio::Waiter::noop()).is_pending());
	assert_eq!(failures.lock().unwrap().len(), 6);
}

/// A handover asked for during a dial that then fails is met by the next dial, which takes the
/// latest tokens, so the session it establishes does not hand over again.
#[kio::test]
async fn a_handover_during_a_failed_dial_is_met_by_the_next() {
	let peer = url("https://peer:1/");
	let mut machine: Reconnect<Url, TestError> =
		Reconnect::new(config(INITIAL, None), vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	drop(server);
	assert!(matches!(next(&mut machine).await, Action::Offline(Some(_))));
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	machine.handover();
	machine.failed(kio::clock::now(), TestError::Dial, Verdict::Retry);
	assert!(matches!(next(&mut machine).await, Action::Retrying(_)));
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (client, _server) = handshake().await;
	machine.connected(kio::clock::now(), client);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	assert!(
		kio::clock::timeout(Duration::from_secs(60), next_any(&mut machine))
			.await
			.is_err(),
		"the dial that met the call handed over again"
	);
}

/// A successor that closes while the session this side left still serves stops that session's
/// handover, which would otherwise end the only session serving, until another is established.
#[kio::test]
async fn a_closed_successor_stops_the_handover_this_side_started() {
	let peer = url("https://peer:1/");
	let config = config(INITIAL, None);
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (busy, _busy_server, _held) = busy_handshake().await;
	machine.connected(kio::clock::now(), busy.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));

	kio::clock::sleep(Duration::from_secs(2)).await;
	machine.handover();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	let (successor, successor_server) = handshake().await;
	machine.connected(kio::clock::now(), successor);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	drop(successor_server);
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Retrying(_)));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));

	// Past the handover the closed successor started.
	kio::clock::sleep(config.goaway.handover * 2).await;
	assert!(
		matches!(machine.poll(kio::clock::now(), &kio::Waiter::noop()), Action::Wait(_)),
		"the only serving session was retired"
	);
	assert!(busy.poll_closed(&kio::Waiter::noop()).is_pending());

	let (successor, _successor_server) = handshake().await;
	machine.connected(kio::clock::now(), successor);
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));
	let established = kio::clock::now();
	assert!(matches!(next_any(&mut machine).await, Action::Retired));
	assert_eq!(kio::clock::now(), established.saturating_add(config.goaway.handover));
}

/// A session on a fallback stays there while the session before it drains, since leaving would
/// cut that one's readers short, then probes as usual.
#[kio::test]
async fn a_probe_waits_for_a_draining_predecessor() {
	let peer = url("https://peer:1/");
	let mut config = Config::default();
	config.goaway.handover = Duration::from_secs(60);
	let mut machine: Reconnect<Url, TestError> = Reconnect::new(config, vec![peer], kio::clock::now()).unwrap();
	assert!(matches!(next(&mut machine).await, Action::Dial(_)));
	let (busy, busy_server, _held) = busy_handshake().await;
	machine.connected(kio::clock::now(), busy.clone());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));

	kio::clock::sleep(Duration::from_secs(2)).await;
	busy_server.goaway(goaway::Goaway::new()).unwrap();
	let left = kio::clock::now();
	assert!(matches!(next_any(&mut machine).await, Action::Migrating));
	assert!(matches!(next_any(&mut machine).await, Action::Dial(_)));
	let (fallback, _fallback_server) = handshake().await;
	machine.connected(kio::clock::now(), fallback);
	machine.fallback(kio::clock::now());
	assert!(matches!(next_any(&mut machine).await, Action::Established(_)));

	let action = next_any(&mut machine).await;
	assert!(matches!(action, Action::Retired), "{action:?}");
	assert!(
		left.elapsed() >= config.goaway.handover,
		"the predecessor was cut short"
	);
	assert!(matches!(next_any(&mut machine).await, Action::Probe(_)));
}
