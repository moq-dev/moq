//! Test-only environment for checking the production policy together with its driver.
//!
//! One configured address, two allowed endpoints and one refused host, plus the caller's target
//! updates over both endpoints with [`Model::with_target_updates`]. Each clock
//! comparison can cross independently, so a stalled dial, its credential answer,
//! the probe and the predecessor cap can race in either order. Represent times by
//! their side of the comparison. The simulated-clock tests check actual durations,
//! jitter and redirect-loop scoring separately.
//!
//! An `Oracle` says from the inputs alone where each dial must go and which session must
//! leave, and never reads the policy's own targets.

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
	/// The caller replaced the live target list.
	#[cfg(feature = "_model")]
	SetTargets(TargetList),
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
	/// The caller asked to restart a dial or wake backoff.
	#[cfg(feature = "_model")]
	Redial,
}

/// The configured addresses a caller may set, in dial order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetList {
	/// The first address alone.
	A,
	/// The second address alone.
	B,
	/// The first address, falling back to the second.
	AB,
	/// The second address, falling back to the first.
	BA,
}

impl TargetList {
	#[cfg(feature = "_model")]
	const ALL: [Self; 4] = [Self::A, Self::B, Self::AB, Self::BA];

	fn addresses(self) -> &'static [Address] {
		match self {
			Self::A => &[Address::A],
			Self::B => &[Address::B],
			Self::AB => &[Address::A, Address::B],
			Self::BA => &[Address::B, Address::A],
		}
	}

	fn position(self, address: Address) -> Option<usize> {
		self.addresses().iter().position(|at| *at == address)
	}
}

/// How a session may leave on its own while the caller updates its targets. Searching both at once
/// takes minutes.
#[cfg(feature = "_model")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Race {
	/// The caller asks for handovers.
	Handover,
	/// Every session lands on the fallback, so it probes the preferred transport.
	Probe,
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
	// Whether this turn asked for a signature.
	signing: bool,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
		self.signing = true;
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

/// What the caller's lists and the peers' redirects say must happen, tracked from the inputs.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Oracle {
	configured: TargetList,
	/// The redirect being followed: where to, and the configured address that led to its peer.
	redirect: Option<(Address, Address)>,
	/// The address the walk under way has reached, or `None` for a walk yet to start.
	walk: Option<usize>,
	live: Option<Peer>,
	draining: Option<Peer>,
	/// The caller asked for a handover no dial has met since.
	asked: bool,
}

/// A session the oracle follows.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Peer {
	target: Address,
	origin: Address,
	/// The caller's update gave it up, so its redirects no longer count.
	leaving: bool,
	/// Whether an update put each address newly ahead of this session's own, under
	/// [`TargetSwitch::Failback`].
	preferred: [bool; 2],
}

impl Oracle {
	/// Where the next dial, or the one in flight, must go.
	fn expected(&self) -> Address {
		match self.redirect {
			Some((to, _)) => to,
			None => self.configured.addresses()[self.walk.unwrap_or(0)],
		}
	}

	/// The dial in flight reached its peer.
	fn connected(&mut self) {
		let target = self.expected();
		self.live = Some(Peer {
			target,
			origin: self.redirect.map_or(target, |(_, origin)| origin),
			leaving: false,
			preferred: [false; 2],
		});
	}

	/// The dial in flight failed. A redirect that did returns to the caller's list.
	fn failed(&mut self) {
		let next = self.walk.map(|at| at + 1);
		self.walk = next.filter(|at| self.redirect.is_none() && *at < self.configured.addresses().len());
		self.redirect = None;
	}

	/// `peer` told us to go to `to`.
	fn redirected(&mut self, peer: Peer, to: Address) {
		if !peer.leaving {
			self.redirect = Some((to, peer.origin));
			self.walk = None;
		}
	}

	/// The live session drains, and a probe already reached its successor's peer.
	fn promoted(&mut self) {
		let live = self.live.take().expect("a probe leaves a live session");
		self.draining = Some(live);
		if self.redirect.is_none() {
			self.walk = self.configured.position(live.target);
			if self.walk.is_none() {
				self.redirect = Some((live.target, live.origin));
			}
		}
	}

	/// The caller replaced its list. `serving` says whether the live session is established.
	#[cfg(feature = "_model")]
	fn updated(&mut self, list: TargetList, switch: TargetSwitch, serving: bool) {
		let old = std::mem::replace(&mut self.configured, list);
		(self.redirect, self.walk) = (None, None);
		// Everything counts as ahead of an address a list leaves out.
		let ahead = |list: TargetList, at: Address, of: Address| {
			list.position(at)
				.is_some_and(|at| list.position(of).is_none_or(|of| at < of))
		};
		if let Some(live) = &mut self.live {
			let adopted = list.position(live.target).is_some() && live.origin != live.target;
			let was = live.origin;
			if adopted {
				live.origin = live.target;
			}
			for at in [Address::A, Address::B] {
				// A redirect to an address already listed changes no rank, and is no reason to
				// return to the one that sent us.
				let ranked = old.position(live.target).is_some() && ahead(old, at, live.target);
				let known = ahead(old, at, was) || adopted && (at == was || ranked);
				let known = known && !live.preferred[at as usize];
				live.preferred[at as usize] =
					switch == TargetSwitch::Failback && ahead(list, at, live.origin) && !known;
			}
			live.leaving = list.position(live.origin).is_none() || live.preferred.contains(&true);
		}
		self.live = self.live.filter(|live| serving || !live.leaving);
		let kept = self.live.is_some_and(|live| !live.leaving);
		if let Some(draining) = &mut self.draining {
			if list.position(draining.target).is_some() {
				draining.origin = draining.target;
			}
			draining.leaving |= !kept || list.position(draining.origin).is_none();
		}
	}
}

/// A reconnect policy with deterministic session and signing handles.
#[derive(PartialEq, Eq)]
pub struct Model {
	core: Policy,
	// The driver owns these jobs until it sees Abandon or completes them.
	flight: Flight,
	oracle: Oracle,
	/// How many more times the caller may replace its list.
	updates_left: u8,
	#[cfg(feature = "_model")]
	race: Option<Race>,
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
			oracle,
			updates_left,
			#[cfg(feature = "_model")]
				race: _,
			busy,
			reported,
			misdial,
		} = source;
		(self.flight, self.oracle, self.updates_left) = (*flight, *oracle, *updates_left);
		(self.busy, self.reported, self.misdial) = (*busy, *reported, *misdial);
		let Core {
			io,
			retry_from_startup,
			config,
			targets,
			configured,
			redirect_origin,
			failure,
			retry,
			redirects,
			phase,
			walk,
			established,
			requested,
			predecessor,
			queue,
			target_switch,
			abandon,
			renewed,
		} = core;
		let to = &mut self.core;
		to.io = *io;
		to.config = *config;
		(to.retry_from_startup, to.established, to.requested) = (*retry_from_startup, *established, *requested);
		(to.target_switch, to.abandon, to.renewed) = (*target_switch, *abandon, *renewed);
		(to.failure, to.walk) = (*failure, *walk);
		to.targets.clone_from(targets);
		to.configured.clone_from(configured);
		to.redirect_origin.clone_from(redirect_origin);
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

/// The flags as one word, and no configuration, which nothing changes after `Model::begin`: a
/// search hashes every state it generates. Naming every field keeps a new one from being missed.
impl Hash for Model {
	fn hash<H: Hasher>(&self, state: &mut H) {
		let Self {
			core,
			flight,
			oracle,
			updates_left,
			#[cfg(feature = "_model")]
				race: _,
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
			redirect_origin,
			failure,
			retry,
			redirects,
			phase,
			walk,
			established,
			requested,
			predecessor,
			queue,
			target_switch: _,
			abandon,
			renewed,
		} = core;
		let World {
			links,
			mode,
			closed,
			committed,
			signing: _,
		} = io;
		let flags = usize::from(*reported)
			| usize::from(*misdial) << 1
			| usize::from(*retry_from_startup) << 2
			| usize::from(*established) << 3
			| usize::from(*requested) << 4
			| usize::from(*closed) << 5
			| usize::from(*committed) << 6
			| usize::from(*busy) << 7;
		state.write_usize(
			flags
				| usize::from(*abandon) << 8
				| usize::from(*renewed) << 9
				| (*flight as usize) << 10
				| (*mode as usize) << 12
				| usize::from(*updates_left) << 14,
		);
		oracle.hash(state);
		for link in links {
			link.hash(state);
		}
		targets.hash(state);
		configured.hash(state);
		redirect_origin.hash(state);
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

	/// Let the caller replace its targets up to `updates` times under `switch`, racing `race`.
	///
	/// Leaves out the peer and timer inputs no update reads, which the other searches cover: a
	/// refused redirect, a session with no answer to the credential, one that closes before its
	/// watcher sees it, and when a predecessor may close early.
	#[cfg(feature = "_model")]
	pub fn with_target_updates(mut self, switch: TargetSwitch, updates: u8, race: Race) -> Self {
		self.core.target_switch = switch;
		self.updates_left = updates;
		self.race = Some(race);
		self
	}

	fn begin(restart: Restart, mode: Mode) -> Self {
		let mut config = Config {
			mode: crate::reconnect::Mode::Redial {
				backoff: Backoff::default(),
				goaway: Handover::default(),
				restart,
			},
			..Config::default()
		};
		// One delay instead of a doubling ladder: only its expiry matters here, and each
		// extra step would multiply the graph without adding a behavior.
		if let crate::reconnect::Mode::Redial { backoff, .. } = &mut config.mode {
			backoff.initial = config.healthy;
			backoff.max = Some(config.healthy);
		}
		let io = World {
			links: Default::default(),
			mode,
			closed: false,
			committed: false,
			signing: false,
		};
		let mut core = Core::new(config, vec![Address::A], now(), io).unwrap();
		core.retry_from_startup = core.io.mode == Mode::Direct;
		Self {
			core,
			flight: Flight::Idle,
			oracle: Oracle {
				configured: TargetList::A,
				redirect: None,
				walk: None,
				live: None,
				draining: None,
				asked: false,
			},
			updates_left: 0,
			#[cfg(feature = "_model")]
			race: None,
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
		self.core.predecessor.as_ref().map(|p| p.cap.at)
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

	fn live(&self) -> Option<&Live<Address, usize, Signature, bool>> {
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
		if self.flight == Flight::Dial && !self.core.abandon {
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
		if self.flight == Flight::Probe && !self.core.abandon {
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
		// A serving session or an answer already latched takes the Handover transition.
		#[cfg(feature = "_model")]
		if self.core.io.mode != Mode::Direct
			&& match &self.core.phase {
				Phase::Signing { .. } | Phase::Dialing(_) => true,
				Phase::Live(live) => {
					let link = self.core.io.links[live.session];
					!live.stage.established() && !link.accepted && !matches!(link.notice, Notice::Received(_))
				}
				Phase::Backoff { until, .. } => *until > now(),
				_ => false,
			} {
			out.push(Event::Redial);
		}
		#[cfg(feature = "_model")]
		if self.updates_left > 0
			&& self.core.io.mode != Mode::Direct
			&& self.core.queue.is_empty()
			&& !self.core.abandon
		{
			let lists = TargetList::ALL.into_iter();
			out.extend(
				lists
					.filter(|list| *list != self.oracle.configured)
					.map(Event::SetTargets),
			);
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
		#[cfg(feature = "_model")]
		if let Some(race) = self.race {
			out.retain(|event| match event {
				Event::Connected { silent, fallback } => !silent && *fallback == (race == Race::Probe),
				Event::Handover => race == Race::Handover,
				Event::Goaway(_, REFUSED) | Event::CloseBeforeWatcher(_) | Event::Idle | Event::Synced => false,
				_ => true,
			});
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
		core.retry.delay = core.config.backoff().initial;
		if let Phase::Backoff { until, .. } = &mut core.phase
			&& *until > now()
		{
			*until = now().saturating_add(core.retry.delay);
		}
		// A stopped cap's instant is only reported, and starting it sets a new one.
		if let Some(p) = &mut core.predecessor
			&& !p.cap.running
		{
			p.cap.at = now().saturating_add(core.config.goaway().handover);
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
		// Only a timeout before the session is established tells a replaced walk from another.
		if !matches!(&core.phase, Phase::Live(live) if !live.stage.established()) {
			core.renewed = false;
			if matches!(core.phase, Phase::Live(_)) {
				self.oracle.walk = None;
			}
		}
		// Only the next update reads which configured address led to a session.
		if self.updates_left == 0 {
			let any = Address::A;
			core.redirect_origin = core.redirect_origin.map(|_| any);
			if let Phase::Live(live) = &mut core.phase {
				live.origin = any;
				live.skipped = None;
			}
			if let Some(old) = &mut core.predecessor {
				(old.target, old.origin) = (any, any);
			}
			self.oracle.redirect = self.oracle.redirect.map(|(to, _)| (to, any));
			if let Some(live) = &mut self.oracle.live {
				(live.origin, live.preferred) = (any, [false; 2]);
			}
			if let Some(old) = &mut self.oracle.draining {
				(old.target, old.origin, old.preferred) = (any, any, [false; 2]);
			}
		}
		// Nothing the peer of a session given up says counts once it drains. A policy that still
		// watches it keeps the notice, to be caught acting on it.
		if let Some(old) = &core.predecessor
			&& old.redirect.is_none()
			&& self.oracle.draining.is_some_and(|peer| peer.leaving)
		{
			core.io.links[old.session].notice = Notice::Handled;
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
				if let Probing::Due(at) = &mut probe.state {
					*at = match *at > now() {
						true => now().saturating_add(PROBE_INITIAL),
						false => now(),
					};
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
				self.busy = false;
				let id = core.io.links.iter().position(|link| link.life == Life::Gone).unwrap();
				core.io.links[id] = Link {
					life: Life::Open,
					silent,
					..Default::default()
				};
				core.connected(now(), id);
				self.oracle.connected();
				if fallback {
					core.fallback(now());
				}
			}
			Event::Failed => {
				self.flight = Flight::Idle;
				core.failed(now(), Failed, Verdict::Retry);
				self.oracle.failed();
				return self.poll();
			}
			#[cfg(feature = "_model")]
			Event::FailedBusy => {
				self.flight = Flight::Idle;
				self.busy = true;
				core.failed(now(), Failed, Verdict::Busy);
				self.oracle.failed();
				return self.poll();
			}
			Event::Probed(success) => {
				let promoted = core.probed(now(), if success { Ok(()) } else { Err(Failed) });
				assert_eq!(std::mem::take(&mut core.io.committed), promoted);
				self.flight = if promoted { Flight::Dial } else { Flight::Idle };
				if promoted {
					self.oracle.promoted();
				}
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
			Event::Handover => {
				core.handover();
				self.oracle.asked = true;
			}
			#[cfg(feature = "_model")]
			Event::Redial => {
				// An unanswered session never served. A restart walks the same targets
				// from the beginning, including a redirect the caller is still following.
				self.oracle.live = None;
				self.oracle.walk = None;
				self.busy &= matches!(core.phase, Phase::Backoff { .. });
				core.redial(now());
			}
			#[cfg(feature = "_model")]
			Event::SetTargets(list) => {
				self.updates_left -= 1;
				let serving = matches!(&core.phase, Phase::Live(live) if live.stage.established());
				core.set_targets(list.addresses().to_vec()).unwrap();
				self.oracle.updated(list, core.target_switch, serving);
				let live = matches!(core.phase, Phase::Live(_));
				assert_eq!(live, self.oracle.live.is_some(), "KeepsListedSession");
				// The replacement walk has yet to find anyone busy.
				self.busy &= live;
			}
			Event::Retire => core.predecessor.as_mut().unwrap().cap.at = now(),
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
		let turn = core.queue.is_empty() && !core.abandon;
		let mut follow = live.is_none() && turn;
		// A dial or signature past its deadline fails once the policy gets to it.
		let expired = |phase: &Phase<Address, usize, Signature, bool>| match phase {
			Phase::Signing { deadline, .. } | Phase::Dialing(Dialing { deadline, .. }) => {
				deadline.as_ref().is_some_and(|(at, _)| *at <= now())
			}
			_ => false,
		};
		let mut failed = turn && expired(&core.phase);
		let refused = !failed && matches!(&core.phase, Phase::Signing { pending, .. } if pending.answer == Some(false));
		let waiting = matches!(core.phase, Phase::Backoff { .. });
		let step = core.poll(now(), &kio::Waiter::noop());
		// The next walk has yet to find anyone busy.
		self.busy &= !waiting || matches!(core.phase, Phase::Backoff { .. });
		// The caller's refusal ends the policy, not an earlier address's lack of capacity.
		self.busy &= !(refused && matches!(core.phase, Phase::Done));
		failed &= !expired(&core.phase);
		if let Some((id, _)) = live
			&& !matches!(&core.phase, Phase::Live(live) if live.session == id)
		{
			let peer = self.oracle.live.take().expect("a live session");
			// A session that timed out before it was established is released on the spot.
			failed = core.io.links[id].life == Life::Gone;
			if failed {
				// With another address to dial, the same turn goes on to the predecessor.
				follow = !matches!(step, Step::Publish(_));
			} else {
				self.oracle.walk = None;
			}
			if core.predecessor.as_ref().is_some_and(|p| p.session == id) {
				let told = matches!(core.io.links[id].notice, Notice::Received(_));
				assert!(told || self.oracle.asked || peer.leaving, "KeepsListedSession");
				self.oracle.asked = false;
				self.oracle.draining = Some(peer);
			}
		}
		if core.predecessor.is_none() {
			self.oracle.draining = None;
		}
		if failed {
			self.oracle.failed();
		}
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
				let peer = self.oracle.draining.expect("a draining session");
				self.oracle.redirected(peer, target);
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
		let signing = std::mem::take(&mut core.io.signing);
		match &core.phase {
			Phase::Signing { pending, .. } => {
				// A dial takes the latest tokens, so it meets every handover asked for before it.
				self.oracle.asked &= !signing;
				self.misdial |= pending.target != self.oracle.expected();
				self.oracle.walk.get_or_insert(0);
			}
			Phase::Live(live) => {
				if let Some(Probe {
					state: Probing::Signing { pending, .. },
					..
				}) = &live.probe
				{
					self.misdial |= Some(pending.target) != self.oracle.live.map(|live| live.target);
				}
			}
			_ => {}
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
				self.misdial |= *dial.target() != self.oracle.expected();
				// A signed one met them when it asked for its signature.
				self.oracle.asked &= core.io.mode == Mode::Dials;
				self.oracle.walk.get_or_insert(0);
				assert!(self.flight == Flight::Idle);
				self.flight = Flight::Dial;
				None
			}
			Step::Probe(attempt) => {
				self.misdial |= Some(*attempt.target()) != self.oracle.live.map(|live| live.target);
				assert!(self.flight == Flight::Idle);
				self.flight = Flight::Probe;
				None
			}
			Step::Abandon => {
				assert!(self.flight != Flight::Idle);
				self.flight = Flight::Idle;
				None
			}
			Step::Wait(at) => {
				if let Some(due) = core.predecessor.as_ref().and_then(|p| p.cap.due()) {
					assert!(at.is_some_and(|at| at <= due), "missed handover deadline");
				}
				if core.predecessor.is_none()
					&& let Phase::Live(live) = &core.phase
					&& live.stage.established()
				{
					// A session waiting out a restart keeps a handover for the redial, but not one
					// the caller gave up.
					let asked = self.oracle.asked && !matches!(live.stage, Stage::Handoff);
					let leaving = self.oracle.live.is_some_and(|live| live.leaving);
					assert!(!asked && !leaving, "HandoverLost");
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
					Write::Migrating(p.session, p.cap.at)
				}
				Change::Retired => Write::Retired,
				Change::Offline(err) => {
					err?;
					Write::Offline
				}
				Change::Retrying(_) => Write::Retrying,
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

#[cfg(test)]
mod tests;
