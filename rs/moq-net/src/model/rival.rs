//! The evidence that the identity a path resolves to went silent while another identity at the
//! path still advances.
//!
//! With standbys on ([`super::front`]), an origin keeps one judge per path and identity an
//! unpinned request for the path resolves to, shared by every front serving it: each front
//! registers its read payload tracks with it as probes. While any probe has a reader of its
//! payload, the judge watches one other identity at the path at a time, its rival: each such probe
//! whose front can reach the rival's route holds a metadata subscription on the rival's copy of
//! the same track. Independent identities number and stamp their groups each their own way, so
//! unlike a standby's alternate route ([`super::standby`]), the rival owes the serving identity
//! nothing, and the evidence is activity: once no probe of the serving identity, on any front,
//! shows progress for the widest of their readers' budgets while the rival reports a frame, the
//! serving identity is silent, and the origin demotes it at the path for the rival. Comparison is
//! still the only evidence, never silence: both quiet moves nothing. A window opens no earlier than
//! the rival's feed of a track began reporting, so the frames that arrive the moment it opens
//! prove nothing.
//!
//! Progress is a frame the probe's copy commits, or a frame the serving identity's own standby
//! reported that the copy still owes: a route that stalled while its publisher still delivers
//! moves to another route of the same identity, never to another identity. Before a verdict, the
//! judge asks each silent probe's standby to sweep the identity's other routes ([`Sweep`]): the
//! standby, which owns its route, counts each one it watched a full budget without a frame the
//! copy owes, however it got there ([`Examined`]), and moves on until it examined every one there
//! when the sweep began, so routes coming and going never hold it up. Any of them delivering is
//! progress, and only once every probe it asked finished, and the rival reports a frame afresh,
//! does the rival replace the identity.
//!
//! When neither identity shows progress for the judge's patience, the widest budget its probes'
//! readers ask now, the rival is no evidence either way, as when its route never answers: the
//! judge moves to the next other identity in turn. A pass reaches every one at the path when it
//! began, one arriving since waiting for the next pass, so every pass ends, and the patience doubles
//! once a pass ends. A first pass at one budget each reaches a live identity however many
//! quiet ones rank first. Progress on either side brings the patience back to one budget.

use std::collections::HashSet;
use std::hash::Hash;
use std::task::Poll;
use std::time::Duration;

use super::standby::{Feed, MAX_DOUBLINGS};
use crate::clock::Instant;
use crate::{Result, track};

/// What the serving identity, and the rival, showed across the probes.
#[derive(Debug)]
pub(super) struct Silence {
	/// When the serving identity last showed progress on a probe, or the watching began.
	heard: Instant,
	/// When either identity last showed progress, or the watching began.
	active: Instant,
}

impl Silence {
	/// Watching from `now`, with nothing heard yet.
	pub(super) fn new(now: Instant) -> Self {
		Self {
			heard: now,
			active: now,
		}
	}

	/// The serving identity showed progress at `now`, which restarts the window.
	pub(super) fn hear(&mut self, now: Instant) {
		self.heard = now;
		self.active = now;
	}

	/// Whether the serving identity showed no progress for `widest` by `now`.
	pub(super) fn silent(&self, now: Instant, widest: Duration) -> bool {
		self.heard.saturating_add(widest) <= now
	}

	/// When neither identity having shown progress since means the rival is quiet, under
	/// `patience`.
	pub(super) fn deadline(&self, patience: Duration) -> Instant {
		self.active.saturating_add(patience)
	}

	/// Whether neither identity showed progress for `patience` by `now`.
	pub(super) fn quiet(&self, now: Instant, patience: Duration) -> bool {
		self.deadline(patience) <= now
	}
}

/// How long the judge waits for either identity to show progress before the rival moves on: the
/// widest budget its probes' readers ask now, doubled for each full pass of quiet rivals since
/// either identity last showed progress.
pub(super) fn patience(widest: Duration, doublings: u32) -> Duration {
	widest.saturating_mul(1 << doublings.min(MAX_DOUBLINGS))
}

/// The serving identity's progress on one probe as last seen.
pub(super) struct Seen {
	progress: Option<(u64, usize)>,
	/// How many groups had arrived at the copy.
	arrived: usize,
}

impl Seen {
	/// Seeing `copy` as it stands.
	pub(super) fn new(copy: Option<&track::Consumer>) -> Self {
		Self {
			progress: copy.and_then(track::Consumer::progress),
			arrived: copy.map_or(0, track::Consumer::arrived),
		}
	}

	/// Whether the serving identity showed progress on the probe since last asked: `copy`
	/// committed a frame, or its standby `owes` one.
	pub(super) fn heard(&mut self, copy: Option<&track::Consumer>, owes: bool) -> bool {
		let seen = copy.and_then(track::Consumer::progress);
		let moved = seen != self.progress;
		self.progress = seen;
		self.arrived = copy.map_or(0, track::Consumer::arrived);
		moved || owes
	}

	/// Ready once a group arrived at `copy` since last asked; registers `waiter` for one otherwise.
	/// What a judge whose patience doubled wakes on, so the serving identity's return brings it back
	/// to one budget at once.
	pub(super) fn poll_arrived(&self, copy: Option<&track::Consumer>, waiter: &kio::Waiter) -> Poll<()> {
		copy.map_or(Poll::Pending, |copy| copy.poll_arrived(self.arrived, waiter))
	}
}

/// What a probe's [`Watch`] saw from the rival on one poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Report {
	/// The rival reported nothing new; the waiter is registered for its next report.
	Pending,
	/// The rival reported a frame before a full budget had elapsed since its feed began reporting.
	Reported,
	/// The rival reported a frame at least a full budget after its feed began reporting.
	Ready,
}

/// One probe's watch on the rival's copy of its track.
pub(super) struct Watch {
	feed: Feed,
	budget: Duration,
	/// When the feed began reporting, before which no window opens.
	since: Option<Instant>,
}

impl Watch {
	/// A watch reading `meta`, the rival's metadata copy of the track (or why there is none), at
	/// the live edge as far back as `budget`.
	pub(super) fn new(meta: Result<track::Consumer>, budget: Duration) -> Self {
		Self {
			feed: Feed::open(meta.map(Some), budget),
			budget,
			since: None,
		}
	}

	/// Read what the rival reported under the readers' `budget` at `now`. Returns [`Report::Ready`]
	/// once the rival reported a frame a full budget after its feed began reporting,
	/// [`Report::Reported`] when it reported sooner, and [`Report::Pending`] otherwise after
	/// registering `waiter` for the next report.
	pub(super) fn poll(
		&mut self,
		silence: &mut Silence,
		budget: Duration,
		now: Instant,
		waiter: &kio::Waiter,
	) -> Report {
		if budget != self.budget {
			self.budget = budget;
			self.feed.update(budget);
		}
		let reading = self.feed.is_reading();
		let mut reported = false;
		self.feed.read(waiter, |_, _| reported = true);
		if reported {
			silence.active = now;
		}
		if !reading && self.feed.is_reading() {
			self.since = Some(now);
		}
		match (reported, self.since) {
			(true, Some(since)) if since.saturating_add(budget) <= now => Report::Ready,
			(true, _) => Report::Reported,
			(false, _) => Report::Pending,
		}
	}
}

/// A judge's ask that each silent probe's standby sweep the serving identity's other routes before
/// a verdict: the probes it asked, as they stood when it began, and the generation numbering it. A
/// probe that came since is not waited for, though its progress still counts, and one that left is
/// waited for no more.
pub(super) struct Sweep<K> {
	generation: u64,
	members: HashSet<K>,
}

impl<K: Eq + Hash> Sweep<K> {
	/// The sweep numbered `generation`, asking `members`.
	pub(super) fn new(generation: u64, members: impl IntoIterator<Item = K>) -> Self {
		Self {
			generation,
			members: members.into_iter().collect(),
		}
	}

	/// Whether it asked `key`.
	pub(super) fn asks(&self, key: &K) -> bool {
		self.members.contains(key)
	}

	/// Whether every probe it asked that is still `active`, each with the latest generation its
	/// standby finished, finished this one. Lets go of the probes that left.
	pub(super) fn done(&mut self, active: impl IntoIterator<Item = (K, u64)>) -> bool {
		let mut present = HashSet::new();
		let mut finished = true;
		for (key, swept) in active {
			if self.members.contains(&key) {
				finished &= swept >= self.generation;
				present.insert(key);
			}
		}
		self.members = present;
		finished
	}
}

/// How long a sweep waits for a route to accept the standby's feed: twice the readers' `budget`,
/// and no less than [`super::standby::DEFAULT_BUDGET`], whatever the standby's own backed-off
/// patience. A route slower than that to answer is passed over.
pub(super) fn setup(budget: Duration) -> Duration {
	budget.saturating_mul(2).max(super::standby::DEFAULT_BUDGET)
}

/// What one probe's standby examined of the serving identity's other routes for a [`Sweep`]: each
/// route counts once the standby watched it a full budget from its feed's acceptance without
/// reporting a frame the copy owes, whichever moved the standby there, so time it already watched
/// counts, and setting up a slow route never does. A route whose feed is not accepted within
/// [`setup`] of the standby being sent there, unanswered or refused, counts too, so none holds a
/// sweep up. It examines the routes there when it began,
/// waiting for none that left since and none that arrived, so every sweep ends however the routes
/// churn.
pub(super) struct Examined {
	generation: u64,
	state: Examining,
}

/// How far a standby got examining its routes.
enum Examining {
	/// It has not looked at the routes yet.
	Fresh,
	/// The routes still to examine, taken from the first look.
	Remaining(HashSet<u64>),
	/// It examined every route.
	Done,
}

/// The route a standby watches, as a sweep weighs it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Watched {
	pub(super) route: u64,
	/// When the standby was sent to the route.
	pub(super) sent: Instant,
	/// When its feed's subscription there was accepted, if it was.
	pub(super) accepted: Option<Instant>,
}

/// What a standby sweeping its routes does next.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Examine {
	/// It examined every route there when the sweep began that is still there.
	Done,
	/// It examined the route it watches: on to the next.
	Move,
	/// Look again then, once the route it watches had its budget.
	Until(Instant),
	/// Look again once it watches a route, or its owed frame settles.
	Wait,
}

impl Examined {
	/// Nothing examined yet for the sweep numbered `generation`.
	pub(super) fn new(generation: u64) -> Self {
		Self {
			generation,
			state: Examining::Fresh,
		}
	}

	pub(super) fn generation(&self) -> u64 {
		self.generation
	}

	/// Whether it examined every route.
	pub(super) fn is_done(&self) -> bool {
		matches!(self.state, Examining::Done)
	}

	/// At `now`, with the standby on `watching`, `owes` whether it reported a frame the copy lacks,
	/// `routes` the routes it takes turns on, and `budget` the readers' budget.
	pub(super) fn step(
		&mut self,
		routes: &[u64],
		watching: Option<Watched>,
		owes: bool,
		budget: Duration,
		now: Instant,
	) -> Examine {
		if let Examining::Fresh = self.state {
			self.state = Examining::Remaining(routes.iter().copied().collect());
		}
		let Examining::Remaining(remaining) = &mut self.state else {
			return Examine::Done;
		};
		remaining.retain(|route| routes.contains(route));
		// Watched a budget from acceptance without an owed frame, or never accepted within the setup
		// after the standby was sent there.
		let until = watching.map(|watched| match watched.accepted {
			Some(accepted) => accepted.saturating_add(budget),
			None => watched.sent.saturating_add(setup(budget)),
		});
		if let (Some(watched), Some(until)) = (watching, until)
			&& !owes && until <= now
		{
			remaining.remove(&watched.route);
		}
		if remaining.is_empty() {
			self.state = Examining::Done;
			return Examine::Done;
		}
		match (watching, until) {
			// Examined, or arrived since the sweep began: on to the next.
			(Some(watched), _) if !remaining.contains(&watched.route) => Examine::Move,
			(Some(_), Some(until)) if !owes => Examine::Until(until),
			_ => Examine::Wait,
		}
	}
}

#[cfg(test)]
mod tests;
