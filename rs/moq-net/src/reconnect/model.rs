//! Test-only environment for checking the production policy together with its driver.
//!
//! One configured address, two allowed endpoints and one refused host. Each clock
//! comparison can cross independently, so a stalled dial, its credential answer,
//! the probe and the predecessor cap can race in either order. Represent times by
//! their side of the comparison. The simulated-clock tests check actual durations,
//! jitter, redirect-loop scoring and multi-address walks separately.

use super::*;
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

const A: &str = "https://relay.test/a";
/// The other destination allowed by the same-host policy.
pub const B: &str = "https://relay.test/b";
/// A cross-host redirect rejected by the default policy.
pub const REFUSED: &str = "https://away.test/";
const ENDPOINTS: [&str; 4] = ["", A, B, REFUSED];
// At most two handles coexist. Recycle a slot only after observing its release,
// so the graph covers arbitrarily many successive sessions.
const SESSIONS: usize = 2;

fn now() -> Instant {
	Instant::ZERO.saturating_add(Duration::from_secs(1))
}

/// A driver, peer or clock input. A completion can arrive between queued publications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
	/// Poll the policy once.
	Poll,
	/// The current dial reached a new session.
	Connected {
		/// The protocol lacks a credential answer.
		silent: bool,
		/// The session reached the peer on the secondary transport.
		fallback: bool,
	},
	/// The dial failed transiently.
	Failed,
	/// The peer refused the first dial for lack of capacity.
	#[cfg(feature = "_model")]
	FailedBusy,
	/// Report whether the primary transport was reachable.
	Probed(bool),
	/// Present or refuse the pending signature.
	Sign(bool),
	/// The peer accepted the credential.
	Accept,
	/// The named session received a GOAWAY.
	Goaway(usize, &'static str),
	/// The named session ended.
	Close(usize),
	/// The peer closed the first session for lack of capacity.
	#[cfg(feature = "_model")]
	CloseBusy(usize),
	/// The session closed while the GOAWAY watcher still reads pending.
	CloseBeforeWatcher(usize),
	/// The predecessor has no active requests.
	Idle,
	/// The live session holds its peer's initial announcements.
	#[cfg(feature = "_model")]
	Synced,
	/// The caller asked for a handover, such as to present renewed tokens.
	#[cfg(feature = "_model")]
	Handover,
	/// The live session reached the healthy threshold.
	Healthy,
	/// The dial or probe reached its deadline.
	Timeout,
	/// The next probe is due.
	ProbeDue,
	/// The backoff expired.
	Backoff,
	/// The handover cap expired.
	Retire,
}

/// One write the driver must publish, including intermediate ones before the next wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
	/// The session can now serve.
	Established(usize),
	/// Serve on the predecessor until the given deadline.
	Migrating(usize, Instant),
	/// Remove the predecessor, disconnecting if it still serves.
	Retired,
	/// The live session ended.
	Offline,
	/// A retry failed.
	Retrying,
	/// The loop ended.
	Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
enum Life {
	#[default]
	Gone,
	Open,
	Closing,
	PeerClosed,
	WatcherPending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
enum Notice {
	#[default]
	Waiting,
	/// A GOAWAY naming this one of [`ENDPOINTS`].
	Received(usize),
	Handled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct Link {
	life: Life,
	silent: bool,
	accepted: bool,
	notice: Notice,
	idle: bool,
	synced: bool,
	/// Closed for lack of capacity.
	busy: bool,
}

/// As one word, as a search hashes both links of every state it generates.
impl Hash for Link {
	fn hash<H: Hasher>(&self, state: &mut H) {
		let Self {
			life,
			silent,
			accepted,
			notice,
			idle,
			synced,
			busy,
		} = *self;
		let notice = match notice {
			Notice::Waiting => 0,
			Notice::Handled => 1,
			Notice::Received(uri) => 2 + uri,
		};
		let flags = usize::from(silent)
			| usize::from(accepted) << 1
			| usize::from(idle) << 2
			| usize::from(synced) << 3
			| usize::from(busy) << 4;
		state.write_usize(flags | (life as usize) << 5 | notice << 8);
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("failed")]
struct Failed;
impl From<Error> for Failed {
	fn from(_: Error) -> Self {
		Self
	}
}
impl From<Failure> for Failed {
	fn from(_: Failure) -> Self {
		Self
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
	Fixed,
	Dials,
	Direct,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct World {
	links: [Link; SESSIONS],
	mode: Mode,
	closed: bool,
	// Previewing a probe must not commit its credential unless it gets through.
	committed: bool,
}

impl Sessions<usize> for World {
	type Handle = usize;
	fn handle(&self, id: &usize) -> usize {
		*id
	}
	fn is_silent(&self, id: &usize) -> bool {
		self.links[*id].silent
	}
	fn accepted(&self, id: &usize, _: &kio::Waiter) -> bool {
		self.links[*id].accepted
	}
	fn goaway(&self, id: &usize, _: &kio::Waiter) -> Poll<crate::Result<goaway::Goaway>> {
		let link = self.links[*id];
		match link.notice {
			Notice::Received(uri) => Poll::Ready(Ok(goaway::Goaway::redirect(ENDPOINTS[uri]))),
			_ if link.life == Life::PeerClosed => Poll::Ready(Err(Error::Closed)),
			_ => Poll::Pending,
		}
	}
	fn closed(&self, id: &usize, _: &kio::Waiter) -> Poll<Error> {
		let link = self.links[*id];
		match link.life {
			_ if link.busy => Poll::Ready(crate::SessionError::TooManyRequests.into()),
			Life::PeerClosed | Life::WatcherPending => Poll::Ready(Error::Closed),
			_ => Poll::Pending,
		}
	}
	fn idle(&self, id: &usize, _: &kio::Waiter) -> bool {
		self.links[*id].idle
	}
	fn synced(&self, id: &usize, _: &kio::Waiter) -> bool {
		// A closed session released its announcements undelivered, which reads the same.
		let link = self.links[*id];
		link.synced || matches!(link.life, Life::PeerClosed | Life::WatcherPending)
	}
	fn drain(&mut self, id: &usize) {
		assert!(!self.committed, "probe committed before draining {id}");
	}
	fn start_close(&mut self, id: &usize) {
		if self.links[*id].life == Life::Open {
			self.links[*id].life = Life::Closing;
		}
	}
	fn retire(&mut self, id: &usize) {
		self.links[*id] = Link::default();
	}
	fn timeout(&mut self, id: &usize) {
		self.links[*id] = Link::default();
	}
}

// The pending question owns its answer, so abandoning it cannot sign a later dial.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Signature {
	target: Address,
	answer: Option<bool>,
}

/// An address the policy may dial. A search clones and hashes one per state, which as a [`Url`]
/// costs more than the step that made it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Address {
	A,
	B,
}

impl Address {
	fn name(self) -> &'static str {
		match self {
			Self::A => A,
			Self::B => B,
		}
	}
}

impl Target for Address {
	fn url(&self) -> &Url {
		static URLS: LazyLock<[Url; 2]> =
			LazyLock::new(|| [Address::A, Address::B].map(|at| at.name().parse().unwrap()));
		&URLS[*self as usize]
	}
	fn fixed(&self) -> bool {
		false
	}
}

impl From<Url> for Address {
	fn from(url: Url) -> Self {
		match url.as_str() {
			A => Self::A,
			B => Self::B,
			#[expect(clippy::panic, reason = "the model must never dial a refused address")]
			_ => panic!("dial to a refused address"),
		}
	}
}

impl Signer<Address, Failed, Signature, bool> for World {
	fn urls(&self) -> Option<&Urls<Address>> {
		(self.mode != Mode::Direct).then_some(&Urls::TARGET)
	}
	fn probe_jitter(delay: Duration) -> Duration {
		delay
	}
	fn retry_jitter(delay: Duration) -> Duration {
		delay
	}
	fn ended(&self) -> Option<Error> {
		None
	}
	fn request(&mut self, url: &Url, _: Option<&Failed>) -> Option<Signature> {
		assert!(!self.closed);
		(self.mode == Mode::Dials).then(|| Signature {
			target: Address::from(url.clone()),
			answer: None,
		})
	}
	fn answer(&mut self, pending: &Signature, _: &kio::Waiter) -> Poll<Result<Vec<auth::Token>, Failed>> {
		match pending.answer {
			Some(true) => Poll::Ready(Ok(vec![pending.target.name().parse().unwrap()])),
			Some(false) => Poll::Ready(Err(Failed)),
			None => Poll::Pending,
		}
	}
	fn attempt(&mut self, target: Address, signed: Option<Vec<auth::Token>>) -> (Attempt<Address>, Option<bool>) {
		let dials = self.mode == Mode::Dials;
		assert_eq!(signed.is_some(), dials, "unsigned attempt");
		if let Some(tokens) = signed {
			assert_eq!(tokens[0].as_str(), target.name(), "stale signature");
		}
		(
			Attempt {
				target,
				token: None,
				signed: dials.then(Vec::new),
				auth: None,
			},
			Some(dials),
		)
	}
	fn commit(&mut self, presented: Option<&bool>) {
		assert_eq!(presented, Some(&(self.mode == Mode::Dials)));
		assert!(!std::mem::replace(&mut self.committed, true), "double commit");
	}
	fn expired(&mut self, failure: Failure) -> Failed {
		failure.into()
	}
	fn close(&mut self) {
		self.closed = true;
	}
}

type Policy = Core<Address, Failed, usize, Signature, bool, World>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flight {
	Idle,
	Dial,
	Probe,
}

/// A reconnect policy with deterministic session and signing handles.
#[derive(PartialEq, Eq)]
pub struct Model {
	core: Policy,
	// The driver owns these jobs until it sees Abandon or completes them.
	flight: Flight,
	// Independent record of the destination assigned by the peer.
	target: Address,
	/// The peer ended the latest walk for lack of capacity before any session was established.
	busy: bool,
	reported: bool,
	misdial: bool,
}

impl Clone for Model {
	fn clone(&self) -> Self {
		Self {
			core: self.core.clone(),
			..*self
		}
	}

	/// In place, as a search copies a state for each step it takes from it.
	fn clone_from(&mut self, source: &Self) {
		let Self {
			core,
			flight,
			target,
			busy,
			reported,
			misdial,
		} = source;
		(self.flight, self.target) = (*flight, *target);
		(self.busy, self.reported, self.misdial) = (*busy, *reported, *misdial);
		let Core {
			io,
			retry_from_startup,
			config,
			targets,
			configured,
			failure,
			retry,
			redirects,
			phase,
			walk,
			established,
			requested,
			predecessor,
			queue,
		} = core;
		let to = &mut self.core;
		to.io = *io;
		to.config = *config;
		(to.retry_from_startup, to.established, to.requested) = (*retry_from_startup, *established, *requested);
		(to.failure, to.walk) = (*failure, *walk);
		to.targets.clone_from(targets);
		to.configured.clone_from(configured);
		to.retry.clone_from(retry);
		to.redirects.clone_from(redirects);
		to.predecessor.clone_from(predecessor);
		match (&mut to.phase, phase) {
			(Phase::Live(to), Phase::Live(live)) => Live::clone_from(to, live),
			(to, phase) => *to = phase.clone(),
		}
		// Most states have nothing queued.
		if !(to.queue.is_empty() && queue.is_empty()) {
			to.queue.clone_from(queue);
		}
	}
}

/// The flags as one word, and no configuration, which nothing changes after [`Model::begin`]: a
/// search hashes every state it generates. Naming every field keeps a new one from being missed.
impl Hash for Model {
	fn hash<H: Hasher>(&self, state: &mut H) {
		let Self {
			core,
			flight,
			target,
			busy,
			reported,
			misdial,
		} = self;
		let Core {
			io,
			retry_from_startup,
			config: _,
			targets,
			configured,
			failure,
			retry,
			redirects,
			phase,
			walk,
			established,
			requested,
			predecessor,
			queue,
		} = core;
		let World {
			links,
			mode,
			closed,
			committed,
		} = io;
		let flags = usize::from(*reported)
			| usize::from(*misdial) << 1
			| usize::from(*retry_from_startup) << 2
			| usize::from(*established) << 3
			| usize::from(*requested) << 4
			| usize::from(*closed) << 5
			| usize::from(*committed) << 6
			| usize::from(*busy) << 7;
		state.write_usize(flags | (*flight as usize) << 8 | (*target as usize) << 10 | (*mode as usize) << 11);
		for link in links {
			link.hash(state);
		}
		targets.hash(state);
		configured.hash(state);
		failure.hash(state);
		retry.hash(state);
		redirects.hash(state);
		phase.hash(state);
		walk.hash(state);
		predecessor.hash(state);
		queue.hash(state);
	}
}

impl Model {
	/// Begin a single-address walk, with fixed or per-dial credentials.
	pub fn new(restart: Restart, dials: bool) -> Self {
		Self::begin(restart, if dials { Mode::Dials } else { Mode::Fixed })
	}

	/// Model the direct peer runner with startup retries and in-place handoff.
	pub fn direct() -> Self {
		Self::begin(Restart::Handoff, Mode::Direct)
	}

	fn begin(restart: Restart, mode: Mode) -> Self {
		let mut config = Config {
			restart,
			..Config::default()
		};
		// One delay instead of a doubling ladder: only its expiry matters here, and each
		// extra step would multiply the graph without adding a behavior.
		config.backoff.initial = config.backoff.healthy;
		config.backoff.max = Some(config.backoff.healthy);
		let io = World {
			links: Default::default(),
			mode,
			closed: false,
			committed: false,
		};
		let mut core = Core::new(config, vec![Address::A], now(), io).unwrap();
		core.retry_from_startup = core.io.mode == Mode::Direct;
		Self {
			core,
			flight: Flight::Idle,
			target: Address::A,
			busy: false,
			reported: false,
			misdial: false,
		}
	}

	/// The predecessor still held for drain, including a graceful close in progress.
	pub fn predecessor(&self) -> Option<usize> {
		self.core.predecessor.as_ref().map(|p| p.session)
	}

	/// The predecessor whose handover is running out, rather than waiting for a successor.
	pub fn expiring(&self) -> Option<usize> {
		(self.core.predecessor.as_ref())
			.filter(|p| p.cap.due().is_some())
			.map(|p| p.session)
	}

	/// When the predecessor's handover ends, as [`Reconnect::predecessor`] reports it.
	pub fn deadline(&self) -> Option<Instant> {
		self.core.predecessor.as_ref().map(|p| p.cap.at())
	}

	/// A young session the restarting process must close before redial.
	pub fn waiting_for_close(&self) -> Option<usize> {
		match &self.core.phase {
			Phase::Live(live) if matches!(live.stage, Stage::Handoff) => Some(live.session),
			_ => None,
		}
	}

	/// The loop has published its last action.
	pub fn done(&self) -> bool {
		matches!(self.core.phase, Phase::Done) && self.core.queue.is_empty()
	}

	fn live(&self) -> Option<&Live<usize, Signature, bool>> {
		match &self.core.phase {
			Phase::Live(live) => Some(live),
			_ => None,
		}
	}

	/// Enumerate peer, caller and independent timer inputs between two policy polls.
	pub fn events(&self, out: &mut Vec<Event>) {
		if self.done() {
			return;
		}
		out.push(Event::Poll);
		if self.flight == Flight::Dial {
			out.push(Event::Failed);
			// Direct peers retry every failure, and so does an established policy.
			#[cfg(feature = "_model")]
			if self.core.fail_fast() {
				out.push(Event::FailedBusy);
			}
			for silent in [false, true] {
				for fallback in [false, true] {
					out.push(Event::Connected { silent, fallback });
				}
			}
		}
		if self.flight == Flight::Probe {
			out.extend([Event::Probed(false), Event::Probed(true)]);
		}
		let mut timeout = None;
		match &self.core.phase {
			Phase::Signing { pending, deadline, .. } => {
				if pending.answer.is_none() {
					out.extend([Event::Sign(false), Event::Sign(true)]);
				}
				timeout = deadline.as_ref().map(|d| d.0);
			}
			Phase::Dialing(dial) => timeout = dial.deadline.as_ref().map(|d| d.0),
			Phase::Backoff { until, .. } if *until > now() => out.push(Event::Backoff),
			Phase::Live(live) => {
				let link = &self.core.io.links[live.session];
				if link.life == Life::Open {
					if !live.stage.established() && !link.accepted && !link.silent {
						out.push(Event::Accept);
					}
					#[cfg(feature = "_model")]
					if self.core.fail_fast() {
						out.push(Event::CloseBusy(live.session));
					}
					if live.since == now() && !matches!(live.stage, Stage::Observed(_)) {
						out.push(Event::Healthy);
					}
				}
				if let Stage::Pending(deadline) = &live.stage
					&& !link.silent
				{
					timeout = deadline.as_ref().map(|d| d.0);
				}
				if let Some(probe) = &live.probe {
					match &probe.state {
						Probing::Due(at) if *at > now() => out.push(Event::ProbeDue),
						Probing::Signing { pending, deadline } => {
							if pending.answer.is_none() {
								out.extend([Event::Sign(false), Event::Sign(true)]);
							}
							timeout = *deadline;
						}
						Probing::Dialing { deadline, .. } => timeout = *deadline,
						_ => {}
					}
				}
			}
			_ => {}
		}
		if timeout.is_some_and(|at| at > now()) {
			out.push(Event::Timeout);
		}
		// Peer links never ask, and one held already absorbs the next.
		#[cfg(feature = "_model")]
		if self.core.io.mode != Mode::Direct
			&& !self.core.requested
			&& matches!(
				self.core.phase,
				Phase::Live(_) | Phase::Dialing(_) | Phase::Signing { .. }
			) {
			out.push(Event::Handover);
		}
		if let Some(pred) = &self.core.predecessor {
			if pred.cap.due().is_some_and(|at| at > now()) {
				out.push(Event::Retire);
			}
			// Read only while a successor serves, so either arriving sooner looks the same.
			if let Some(live) = self.live()
				&& live.stage.established()
				&& !pred.closing
			{
				if self.core.io.links[pred.session].life == Life::Open && !self.core.io.links[pred.session].idle {
					out.push(Event::Idle);
				}
				#[cfg(feature = "_model")]
				if self.core.io.links[live.session].life == Life::Open && !self.core.io.links[live.session].synced {
					out.push(Event::Synced);
				}
			}
		}
		for (id, link) in self.core.io.links.iter().enumerate() {
			if matches!(link.life, Life::Open | Life::Closing) {
				out.push(Event::Close(id));
				if self.flight == Flight::Probe
					&& self.live().is_some_and(|l| l.session == id)
					&& link.notice == Notice::Waiting
				{
					out.push(Event::CloseBeforeWatcher(id));
				}
				if link.notice == Notice::Waiting {
					out.extend(ENDPOINTS.map(|uri| Event::Goaway(id, uri)));
				}
			}
		}
	}

	/// Advance one input, returning at most one publication, as Connection::run does.
	pub fn step(&mut self, event: Event) -> Option<Write> {
		let write = self.input(event);
		self.normalize();
		write
	}

	// Retain everything a transition or rule reads. The cap equals healthy here,
	// so healthy departures always reset the loop detector and young ones always
	// back off, whether looped or not. There is no retry window or error payload.
	// All positive waits have the same single expiry event.
	fn normalize(&mut self) {
		let core = &mut self.core;
		self.busy &= !core.established;
		core.redirects.reset();
		core.retry.last = None;
		core.retry.delay = core.config.backoff.initial;
		if let Phase::Backoff { until, .. } = &mut core.phase
			&& *until > now()
		{
			*until = now().saturating_add(core.retry.delay);
		}
		// A stopped cap's instant is only reported, and starting it sets a new one.
		if let Some(Cap::Ours { at, running: false }) = core.predecessor.as_mut().map(|p| &mut p.cap) {
			*at = now().saturating_add(core.config.goaway.handover);
		}
		// Whether a predecessor carries nothing or its successor has synced is read only while
		// that successor serves, until the graceful close starts.
		let serving = matches!(&core.phase, Phase::Live(live) if live.stage.established());
		let closing = core.predecessor.as_ref().is_some_and(|p| p.closing);
		for (id, link) in core.io.links.iter_mut().enumerate() {
			if core.predecessor.as_ref().is_some_and(|p| p.session == id) {
				link.silent = false;
				link.accepted = false;
				link.synced = false;
				link.idle &= serving && !closing;
			} else if !matches!(&core.phase, Phase::Live(live) if live.session == id)
				&& matches!(link.life, Life::PeerClosed | Life::WatcherPending)
				&& !matches!(core.phase, Phase::Done)
			{
				*link = Link::default();
			}
		}
		if let Phase::Live(live) = &mut core.phase {
			if core.predecessor.is_none() || !serving || closing {
				core.io.links[live.session].synced = false;
			}
			if live.stage.established() {
				let link = &mut core.io.links[live.session];
				link.silent = false;
				link.accepted = false;
				link.busy = false;
				if matches!(live.stage, Stage::Handoff) {
					link.notice = Notice::Handled;
				}
			}
			if let Some(probe) = &mut live.probe {
				probe.delay = PROBE_INITIAL;
				if let Probing::Due(at) = &mut probe.state
					&& *at > now()
				{
					*at = now().saturating_add(PROBE_INITIAL);
				}
			}
		}
	}

	fn input(&mut self, event: Event) -> Option<Write> {
		let core = &mut self.core;
		match event {
			Event::Poll => return self.poll(),
			Event::Connected { silent, fallback } => {
				self.flight = Flight::Idle;
				let id = core.io.links.iter().position(|link| link.life == Life::Gone).unwrap();
				core.io.links[id] = Link {
					life: Life::Open,
					silent,
					..Default::default()
				};
				core.connected(now(), id);
				if fallback {
					core.fallback(now());
				}
			}
			Event::Failed => {
				self.flight = Flight::Idle;
				self.target = Address::A;
				core.failed(now(), Failed, Verdict::Retry);
				return self.poll();
			}
			#[cfg(feature = "_model")]
			Event::FailedBusy => {
				self.flight = Flight::Idle;
				self.busy = true;
				core.failed(now(), Failed, Verdict::Busy);
				return self.poll();
			}
			Event::Probed(success) => {
				let promoted = core.probed(now(), if success { Ok(()) } else { Err(Failed) });
				assert_eq!(std::mem::take(&mut core.io.committed), promoted);
				self.flight = if promoted { Flight::Dial } else { Flight::Idle };
				return self.poll();
			}
			Event::Goaway(id, uri) => {
				let uri = ENDPOINTS.iter().position(|named| *named == uri).unwrap();
				core.io.links[id].notice = Notice::Received(uri);
			}
			Event::Close(id) => core.io.links[id].life = Life::PeerClosed,
			#[cfg(feature = "_model")]
			Event::CloseBusy(id) => {
				self.busy = true;
				core.io.links[id].life = Life::PeerClosed;
				core.io.links[id].busy = true;
			}
			Event::CloseBeforeWatcher(id) => core.io.links[id].life = Life::WatcherPending,
			Event::Idle => core.io.links[core.predecessor.as_ref().unwrap().session].idle = true,
			#[cfg(feature = "_model")]
			Event::Synced => {
				let Phase::Live(live) = &core.phase else { unreachable!() };
				core.io.links[live.session].synced = true;
			}
			#[cfg(feature = "_model")]
			Event::Handover => core.handover(),
			Event::Retire => match &mut core.predecessor.as_mut().unwrap().cap {
				Cap::Peer(at) | Cap::Ours { at, .. } => *at = now(),
			},
			_ => match &mut core.phase {
				Phase::Backoff { until, .. } => *until = now(),
				Phase::Signing { pending, .. } if matches!(event, Event::Sign(_)) => {
					let Event::Sign(success) = event else { unreachable!() };
					pending.answer = Some(success);
				}
				Phase::Signing { deadline, .. } | Phase::Dialing(Dialing { deadline, .. }) => {
					deadline.as_mut().unwrap().0 = now()
				}
				Phase::Live(live) => match event {
					Event::Accept => core.io.links[live.session].accepted = true,
					Event::Healthy => live.since = Instant::ZERO,
					Event::Timeout if !live.stage.established() => {
						let Stage::Pending(Some((at, _))) = &mut live.stage else {
							unreachable!()
						};
						*at = now();
					}
					_ => match &mut live.probe.as_mut().unwrap().state {
						Probing::Due(at) => *at = now(),
						Probing::Signing { pending, .. } if matches!(event, Event::Sign(_)) => {
							let Event::Sign(success) = event else { unreachable!() };
							pending.answer = Some(success);
						}
						Probing::Signing { deadline, .. } | Probing::Dialing { deadline, .. } => {
							*deadline = Some(now())
						}
					},
				},
				_ => unreachable!(),
			},
		}
		None
	}

	fn poll(&mut self) -> Option<Write> {
		let live = self.live().map(|l| (l.session, l.since));
		let pred = self.predecessor();
		let closing = self.core.predecessor.as_ref().is_some_and(|p| p.closing);
		let core = &mut self.core;
		// A pending redirect on a draining fallback wins over a signature or dial
		// on the next policy turn without a live session, if the peer survives it.
		let follow = live.is_none() && core.queue.is_empty();
		let waiting = matches!(core.phase, Phase::Backoff { .. });
		let step = core.poll(now(), &kio::Waiter::noop());
		// The next walk has yet to find anyone busy.
		self.busy &= !waiting || matches!(core.phase, Phase::Backoff { .. });
		if let Some(p) = &core.predecessor
			&& (follow || pred != Some(p.session))
			&& let Notice::Received(uri) = core.io.links[p.session].notice
		{
			// The peer's latch survives handback independently of the policy's
			// watch. Only the turn that owes a redirect can discharge it.
			if core.io.mode == Mode::Direct {
				if pred != Some(p.session) {
					assert!(live.is_some_and(|(_, since)| since < now()), "DirectHandoff");
				}
			} else if let Some(target) = [Address::A, Address::B]
				.into_iter()
				.find(|at| at.name() == ENDPOINTS[uri])
			{
				self.target = target;
				self.misdial |= core.targets[0] != target;
			}
			core.io.links[p.session].notice = Notice::Handled;
		}
		if !closing && core.predecessor.as_ref().is_some_and(|p| p.closing) {
			let successor = live.map(|(id, _)| core.io.links[id]);
			assert!(
				successor.is_some_and(|link| link.synced && matches!(link.life, Life::Open)),
				"IdleClose"
			);
		}
		if let Phase::Signing { pending, .. } = &core.phase {
			self.misdial |= pending.target != self.target;
		}
		if self.flight == Flight::Probe
			&& matches!(
				step,
				Step::Publish(Change::Migrating | Change::Offline(_) | Change::Done(_))
			) {
			self.flight = Flight::Idle;
		}
		let committed = std::mem::take(&mut core.io.committed);
		assert_eq!(committed, matches!(step, Step::Dial(_)));
		match step {
			Step::Dial(dial) => {
				self.misdial |= *dial.target() != self.target;
				assert!(self.flight == Flight::Idle);
				self.flight = Flight::Dial;
				None
			}
			Step::Probe(attempt) => {
				self.misdial |= *attempt.target() != self.target;
				assert!(self.flight == Flight::Idle);
				self.flight = Flight::Probe;
				None
			}
			Step::Abandon => {
				assert!(self.flight != Flight::Idle);
				if self.flight == Flight::Dial && matches!(core.phase, Phase::Backoff { .. }) {
					self.target = Address::A;
				}
				self.flight = Flight::Idle;
				None
			}
			Step::Wait(at) => {
				if let Some(due) = core.predecessor.as_ref().and_then(|p| p.cap.due()) {
					assert!(at.is_some_and(|at| at <= due), "missed handover deadline");
				}
				if core.predecessor.is_none()
					&& core.requested
					&& let Phase::Live(live) = &core.phase
				{
					assert!(
						!live.stage.established() || matches!(live.stage, Stage::Handoff),
						"HandoverLost"
					);
				}
				None
			}
			Step::Established(id) => {
				let (session, since) = live.unwrap();
				assert_eq!(id, session);
				let link = core.io.links[id];
				assert!(
					link.accepted || matches!(link.notice, Notice::Received(_)) || (link.silent && since < now()),
					"ConnectedMeansEstablished"
				);
				self.reported = true;
				Some(Write::Established(id))
			}
			Step::Publish(change) => Some(match change {
				Change::Migrating => {
					let p = core.predecessor.as_ref().unwrap();
					Write::Migrating(p.session, p.cap.at())
				}
				Change::Retired => Write::Retired,
				Change::Offline(err) => {
					err?;
					Write::Offline
				}
				Change::Retrying(_) => {
					if core.configured.is_none() {
						self.target = Address::A;
					}
					Write::Retrying
				}
				Change::Done(_) => Write::Done,
			}),
		}
	}

	/// Check the driver's live and draining slots after each input, even mid-queue.
	pub fn check(
		&self,
		shown: Option<(usize, bool)>,
		draining: Option<usize>,
		offline: bool,
		closed: bool,
	) -> Result<(), &'static str> {
		let core = &self.core;
		let live = self.live();
		let pred = self.predecessor();
		if self.misdial {
			return Err("RedirectFollowed");
		}
		if core.io.mode == Mode::Direct {
			if matches!(core.phase, Phase::Done)
				|| core.targets[0] != Address::A
				|| live.is_some_and(|l| l.probe.is_some())
			{
				return Err("DirectPeer");
			}
		} else if matches!(core.phase, Phase::Backoff { .. }) && !core.established && !self.busy {
			return Err("FirstWalkFailsFast");
		} else if matches!(core.phase, Phase::Done) && self.busy {
			return Err("BusyRetries");
		}
		if core.established != self.reported {
			return Err("EstablishedReported");
		}
		if let Some((id, _)) = shown
			&& matches!(core.io.links[id].life, Life::Gone | Life::Closing)
		{
			return Err("NoStaleSession");
		}
		if !matches!(core.phase, Phase::Done) {
			for (id, link) in core.io.links.iter().enumerate() {
				if matches!(link.life, Life::Open | Life::Closing)
					&& Some(id) != pred
					&& Some(id) != live.map(|l| l.session)
				{
					return Err("NoOrphan");
				}
			}
		}
		if offline && pred.is_some_and(|id| core.io.links[id].life == Life::Open) {
			return Err("OfflineMeansNothingServes");
		}
		if self.done() != closed || core.io.closed != matches!(core.phase, Phase::Done) {
			return Err("Terminal");
		}
		if draining != pred
			|| shown
				!= live
					.filter(|l| l.stage.established())
					.map(|l| (l.session, false))
					.or_else(|| {
						core.predecessor
							.as_ref()
							.filter(|p| !p.closing)
							.map(|p| (p.session, true))
					}) {
			return Err("StatusTruthful");
		}
		Ok(())
	}
}

#[cfg(all(test, feature = "async"))]
mod tests;
