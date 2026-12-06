//! The origin's failover as a state machine.
//!
//! A [`Front`] is one path served through one broadcast: it picks the source it
//! serves from and splices each logical track from that source's copy (its readers
//! read the copy; see `super::resume`), re-splicing when the source is replaced and
//! refusing what a source will not serve. Everything here is plain data: [`Front::step`] takes one
//! [`Event`] and returns the [`Action`]s to perform, without locks or waiters.
//! The origin's driver task feeds events from the world (the route table, the
//! sources, the tracks, the clock) and executes the actions; see
//! `origin::run_front`.
//!
//! The driver only offers a front routes that serve its broadcast: those of the
//! identity it first resolved, at its newest epoch, whose tracks resume where they
//! stopped since the identity promises one continuous key space. An identity a
//! session minted, for a wire that carries none, promises nothing past its route:
//! that route can answer a re-request with another stream, so a track whose copy
//! fails there ends with the error instead of re-splicing. Another
//! identity winning the path leaves the front alone: its readers stay until they
//! leave or its routes go, and new requests get a fresh front for the winner.
//!
//! A front nothing needs retires: once every track is forgotten (after the linger,
//! so a returning reader still finds the cache) and no consumer holds its broadcast,
//! it ends, and the next request mints a fresh one. That includes a front still asking
//! a route, so the request it held learns nobody waits on it; a front waiting for a
//! route to appear is not idle.
//!
//! A front with standbys on ([`Front::with_standby`]) also holds sources on the other routes
//! of its identity, its alternates. Each read payload track watches one with a metadata
//! subscription (the driver compares it with the track's copy) and moves to it alone when its
//! own copy lags: the track then reads that alternate's copy, and the route it left serves it
//! again only once the alternate stops. Every other track stays where it is.
//!
//! Sources and tracks are named by ids and names, never handles, so a
//! transition can be checked in a unit test by comparing the actions it emits.

use std::{
	collections::{BTreeMap, BTreeSet, HashSet},
	time::Duration,
};

use crate::{Error, clock::Instant, track};

/// A route the table selected for the front: the entry id, whether it is a
/// broadcast published on this origin, and whether its identity was carried rather
/// than minted by a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
	pub route: u64,
	pub local: bool,
	/// Whether a track whose copy failed may be asked for again through the route:
	/// a carried identity says the answer is the same stream. A minted one names the
	/// announcement, and the route could answer with whatever stream now wins upstream.
	pub carried: bool,
	/// Whether the route is a lite-07 claim, which the route layer keeps in the table
	/// through its debounce once its session closes; see [`Front::waiting`].
	pub claim: bool,
}

/// Why an upstream request through a route did not produce a source.
#[derive(Clone, Debug)]
pub(super) struct Refusal {
	pub err: Error,
	/// Whether the route still wins the path. A refusal from a standing route
	/// is the path's answer and ends the front; one from a route that retracted
	/// or was beaten while pending only means the table moved.
	pub standing: bool,
}

/// What happened in the world.
#[derive(Clone, Debug)]
pub(super) enum Event {
	/// The routes covering the path were re-read: the best route, if
	/// any, whether the serving source has begun closing, and whether another identity than
	/// the front's wins the path among every route a reader of its horizon sees. The front
	/// never splices onto that identity and new requests take a fresh front.
	Selected {
		best: Option<Candidate>,
		serving_closing: bool,
		superseded: bool,
	},
	/// The request through `route` resolved with a source (registered under the
	/// given id by the driver) or was refused.
	Resolved { route: u64, result: Result<u64, Refusal> },
	/// A source closed: it will never serve again.
	SourceClosed { source: u64 },
	/// The front's broadcast handed out a new logical track to serve. It has no
	/// reader until [`Event::Wanted`] says so.
	TrackAssigned { track: track::Key, now: Instant },
	/// A source answered a track query: its copy's metadata, or a refusal.
	/// `closing` is whether the source has begun closing, in which case a
	/// refusal is not held against it: it is on its way out.
	TrackInfo {
		track: track::Key,
		source: u64,
		closing: bool,
		result: Result<track::Info, Error>,
		/// The Retry Interval an upstream refusal asked for, kept with the refusal.
		retry: Option<Duration>,
	},
	/// The spliced copy of a track ended: completed, or died. `delivered` is
	/// whether it produced anything since it was spliced in; a copy that died
	/// without delivering refused the track.
	TrackEnded {
		track: track::Key,
		source: u64,
		closing: bool,
		result: Result<(), Error>,
		delivered: bool,
	},
	/// A reader arrived on the track.
	Wanted { track: track::Key },
	/// The last reader left the track. A finished track is read until nothing holds it,
	/// such as a fetch still reading a group, which keeps moving off a dying route.
	Unwanted { track: track::Key, now: Instant },
	/// The armed deadline passed.
	Deadline { now: Instant },
	/// The driver let go of a track the machine asked it to [`Action::Forget`].
	/// Not fed when a reader arrived first: [`Event::Wanted`] follows instead.
	Forgotten { track: track::Key },
	/// A consumer took hold of the front's broadcast: a request joined it, or the
	/// driver declined an [`Action::Retire`] because one did.
	Held,
	/// The last consumer let go of the front's broadcast.
	Unheld,
	/// The front's broadcast closed, whether the driver closed it for an
	/// [`Action::Retire`] or something else did: nobody can join it now.
	Retired,
	/// The origin is tearing down.
	Closed,
	/// The routes of the front's identity other than the best one, best first, which a track's
	/// standby may watch and move to. Fed only to a front with standbys on, after a selection.
	Alternates { routes: Vec<Candidate> },
	/// The request through the alternate `route` resolved with a source (registered under the
	/// given id by the driver), or was refused.
	AlternateResolved { route: u64, result: Result<u64, Error> },
	/// The copy `track` reads lags what its standby reported by more than its readers' budget.
	Lagged { track: track::Key },
	/// Neither the copy `track` reads nor its standby showed progress for the standby's patience.
	Quiet { track: track::Key },
}

/// What the driver does in the world.
#[derive(Clone, Debug)]
pub(super) enum Action {
	/// Ask the route table for the best route and feed it back as
	/// [`Event::Selected`].
	Reselect,
	/// Request the path through `route`; feed the outcome back as
	/// [`Event::Resolved`].
	Request { route: u64 },
	/// Drop the driver's source handle, keeping its pending track queries when `drain` is true.
	Detach { source: u64, drain: bool },
	/// Resolve the requesters parked on the front: it has a source.
	Resolve,
	/// Ask `source` for its copy of `track`; feed the answer back as
	/// [`Event::TrackInfo`].
	Query { track: track::Key, source: u64 },
	/// Splice `source`'s copy of `track` in: each reader resumes on it where it stopped.
	Splice { track: track::Key, source: u64 },
	/// Drop the source copy of `track`: nobody reads it, and a returning reader gets a
	/// fresh one.
	Park { track: track::Key },
	/// Remove `track` from the broadcast and drop everything behind it, unless a reader
	/// arrived meanwhile: it went unread for the linger, or the source is local.
	/// Feed back [`Event::Forgotten`] once it is gone.
	Forget { track: track::Key },
	/// Ask `source` for its copy of the finished `track`, for the reads still holding it:
	/// a group read on it continues from that copy if its own route dies. Nothing to do
	/// when nothing holds the track; else feed the answer back as [`Event::TrackInfo`].
	Reroute { track: track::Key, source: u64 },
	/// No source will replace the copy of the finished `track` any more: a group read on it
	/// fails once its own route does, rather than wait for one.
	Conclude { track: track::Key },
	/// The logical track completed.
	Finish { track: track::Key },
	/// The logical track failed for good, with the Retry Interval of the upstream refusal it
	/// carries, if any.
	Abort {
		track: track::Key,
		err: Error,
		retry: Option<Duration>,
	},
	/// Arm (or clear) the deadline the front wants to be woken at.
	Arm { at: Option<Instant> },
	/// Nothing needs the front: close its broadcast unless a consumer took hold of it
	/// since, then feed back [`Event::Retired`], or [`Event::Held`] when one did.
	Retire,
	/// The front is over: leave the origin's front table first, so nothing joins it
	/// as it ends, then reject the parked requesters with `err`, leave each read
	/// track to end with the copy it is spliced from or still waiting on, abort the
	/// rest with `err`, and drop every source.
	End { err: Error },
	/// Request the path through the alternate `route`, keeping the serving source; feed the
	/// outcome back as [`Event::AlternateResolved`]. Its source leaves with [`Action::Detach`].
	RequestAlternate { route: u64 },
	/// Open (or replace) `track`'s standby: a metadata subscription on `source`'s copy,
	/// compared with the copy the track reads, feeding back [`Event::Lagged`] once and
	/// [`Event::Quiet`] after `patience` doublings of the readers' budget without progress.
	/// With no `source`, its route still being asked, it only reports quiet, so a route that
	/// never answers gives way to the next.
	Watch {
		track: track::Key,
		source: Option<u64>,
		patience: u32,
	},
	/// Close `track`'s standby.
	Unwatch { track: track::Key },
}

/// A source the front holds on an alternate route of its identity, for a track's standby or
/// for the tracks a standby moved there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Alternate {
	/// Requested; the answer arrives as [`Event::AlternateResolved`].
	Asking,
	/// Its source, by id.
	Attached { source: u64 },
	/// It refused the path, or its source closed: never asked again while it stays an
	/// alternate, since asking would re-request what just ended.
	Spent,
}

/// Where a track stands with respect to its source copy.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TrackState {
	/// No copy: nothing spliced, or the source that served it left.
	Idle,
	/// A source was asked for its copy.
	Querying { source: u64 },
	/// A source's copy is spliced in and being served.
	Spliced { source: u64 },
	/// Nobody reads it: the copy was dropped, and the track stays until the linger
	/// expires and it is forgotten.
	Parked { since: Instant },
}

#[derive(Clone, Debug)]
struct Track {
	state: TrackState,
	/// Sources that refused this track, by id. A refusal is authoritative for
	/// that source; a source that reattaches has a new id and is asked afresh.
	refused: HashSet<u64>,
	/// The alternate routes whose source refused or failed the track: none is watched or asked
	/// for it again while it stands. By route, since standbys detach an alternate's source and
	/// ask it afresh as they come and go.
	shunned: BTreeSet<u64>,
	/// The most recent refusal, reported when every source has refused, with the Retry
	/// Interval an upstream refusal asked for.
	refusal: Option<(Error, Option<Duration>)>,
	/// Why the serving copy died mid-serve, or what a closing source answered, while a
	/// re-splice is awaited. A refusal of that re-splice, or the front ending first, reports
	/// this instead: the source closing is what ended the track.
	lost: Option<Error>,
	/// What the copy died of when its source closed under it with nothing serving the
	/// track. A front ending before another source splices it reports this, but unlike
	/// [`Self::lost`] a refusal does not: the next source's answer is its own verdict.
	closed: Option<Error>,
	/// Whether anyone reads the track: a copy is only spliced in for a reader.
	wanted: bool,
	/// A detached source whose copy still feeds the track until the serving source's
	/// replaces it: a route being beaten keeps serving until then, and keeps serving if
	/// the newcomer refuses the track.
	draining: Option<u64>,
	/// The source whose route lost the track, failing or refusing it as unroutable, which
	/// judges the route, not the track. The track waits for another source, or for the
	/// table to move, rather than ask that source again at once or end; a draining copy
	/// keeps feeding it meanwhile.
	stranded: Option<u64>,
	/// How the track ended, once it did. It stays only until it goes unread for the linger.
	ended: Option<Ended>,
	/// The alternate route a standby moved the track to, whose source serves it instead of
	/// the serving one. While the track asks or reads a source, the route of that source.
	detour: Option<u64>,
	/// The routes the track moved off: none serves it again while the route it moved to does.
	demoted: BTreeSet<u64>,
	/// How many times its standby moved on because neither route showed progress.
	explore: u32,
	/// The alternate route its standby watches, and that route's source once attached, as last
	/// told to the driver.
	watching: Option<(u64, Option<u64>)>,
	/// The alternate routes it holds a use of ([`Front::uses`]), as of its last sync.
	needs: Vec<u64>,
}

/// How a logical track ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
	/// Completed: its readers have all it holds, but a group still read on it moves with
	/// the serving source, from a copy only that group's reads use.
	Finished,
	/// Finished, and the serving source refused it since: nothing is spliced again.
	Concluded,
	/// Failed for good: nothing is spliced again.
	Aborted,
}

/// One front's state; see the module docs.
#[derive(Clone, Debug)]
pub(super) struct Front {
	/// The attached source and the route that produced it.
	serving: Option<(u64, Candidate)>,
	/// Whether the serving source has begun closing, as of the last event that
	/// said. A closing source is never asked for anything again.
	serving_closing: bool,
	/// The route an upstream request is in flight through.
	upstream: Option<Candidate>,
	/// Whether the front's identity lost its path, as of the last selection.
	/// See [`Event::Selected`].
	superseded: bool,
	/// Routes excluded from selection: their source ended while still advertised.
	excluded: HashSet<u64>,
	/// The excluded routes that are claims, while the table still shows them.
	orphans: HashSet<u64>,
	/// Whether the parked requesters were resolved (the first source attached).
	resolved: bool,
	tracks: BTreeMap<track::Key, Track>,
	parked: BTreeSet<(Instant, track::Key)>,
	/// Immutable track metadata, fixed by the first copy of each track until it is
	/// forgotten. Every source of the broadcast must serve the same content.
	info: BTreeMap<track::Key, track::Info>,
	/// How long an unread track stays before it is forgotten.
	linger: Duration,
	/// The deadline last armed, so a step only re-arms on change.
	armed: Option<Instant>,
	/// Whether a consumer holds the front's broadcast. A front starts held by the
	/// request that minted it.
	held: bool,
	/// An [`Action::Retire`] is out, awaiting its answer.
	retiring: bool,
	ended: bool,
	/// Whether a read payload track watches an alternate route and moves there when its own
	/// copy lags; see [`Self::with_standby`].
	standby: bool,
	/// The routes of the front's identity other than the best, best first, as of the last
	/// [`Event::Alternates`].
	alternates: Vec<Candidate>,
	/// The sources held on alternate routes, by route.
	held_alternates: BTreeMap<u64, Alternate>,
	/// How many tracks use each alternate route, for a standby, a detour, or a copy they ask or
	/// read: an alternate is held exactly while one does.
	uses: BTreeMap<u64, usize>,
}

impl Front {
	/// A front with no source and no tracks, held by the request that minted it;
	/// `linger` is how long an unread track stays before it is forgotten.
	pub(super) fn new(linger: Duration) -> Self {
		Self {
			serving: None,
			serving_closing: false,
			upstream: None,
			superseded: false,
			excluded: HashSet::new(),
			orphans: HashSet::new(),
			resolved: false,
			tracks: BTreeMap::new(),
			parked: BTreeSet::new(),
			info: BTreeMap::new(),
			linger,
			armed: None,
			held: true,
			retiring: false,
			ended: false,
			standby: false,
			alternates: Vec::new(),
			held_alternates: BTreeMap::new(),
			uses: BTreeMap::new(),
		}
	}

	/// This front with standbys on or off. On, each read payload track holds a metadata
	/// subscription on the next alternate route of its identity and moves to it once its own
	/// copy lags; off, nothing here costs a message or a source. Read where a track's source
	/// is chosen ([`Self::standby_route`]), so a narrower switch changes one lookup.
	pub(super) fn with_standby(mut self, standby: bool) -> Self {
		self.standby = standby;
		self
	}

	/// Whether a track with payload demand holds a standby.
	pub(super) fn standby(&self) -> bool {
		self.standby
	}

	/// Whether an upstream request through the alternate `route` is still wanted.
	pub(super) fn asking_alternate(&self, route: u64) -> bool {
		self.held_alternates.get(&route) == Some(&Alternate::Asking)
	}

	/// The sources held on alternate routes, which the driver watches for their close.
	pub(super) fn alternate_sources(&self) -> impl Iterator<Item = u64> + '_ {
		self.held_alternates.values().filter_map(|held| match held {
			Alternate::Attached { source } => Some(*source),
			Alternate::Asking | Alternate::Spent => None,
		})
	}

	/// The routes excluded from selection; the driver skips them.
	pub(super) fn excluded_routes(&self) -> &HashSet<u64> {
		&self.excluded
	}

	/// Forget excluded routes that left the table (a reconnect is a fresh entry).
	pub(super) fn retain_routes(&mut self, standing: impl Fn(u64) -> bool) {
		self.excluded.retain(|route| standing(*route));
		self.orphans.retain(|route| self.excluded.contains(route));
	}

	/// Whether a selection that finds no route leaves the front waiting rather than ending.
	/// A claim whose source closed with its session stays in the table, unavailable, until
	/// another session serves it, a detour that may be learned only a round trip later and
	/// always arrives as another route, or until its debounce runs out. Its own route is
	/// never asked again: it would re-request the broadcast that just ended.
	pub(super) fn waiting(&self) -> bool {
		!self.orphans.is_empty()
	}

	/// The route an upstream request is in flight through, if any.
	pub(super) fn asking(&self) -> Option<u64> {
		self.upstream.map(|upstream| upstream.route)
	}

	/// The route the attached source came through, if any.
	pub(super) fn serving_route(&self) -> Option<u64> {
		self.serving.map(|(_, candidate)| candidate.route)
	}

	/// The attached source, if any.
	pub(super) fn serving(&self) -> Option<u64> {
		self.serving.map(|(source, _)| source)
	}

	/// Why `track`'s serving copy died, while its re-splice is still awaited. A track the
	/// front ends meanwhile ends with this rather than the front's end.
	pub(super) fn lost(&self, track: &track::Key) -> Option<Error> {
		let track = self.tracks.get(track)?;
		track.lost.clone().or_else(|| track.closed.clone())
	}

	/// Whether the front is over.
	#[cfg(test)]
	fn ended(&self) -> bool {
		self.ended
	}

	/// Apply one event and return what to do about it. Nothing after [`Action::End`].
	pub(super) fn step(&mut self, event: Event) -> Vec<Action> {
		let mut actions = Vec::new();
		if self.ended {
			return actions;
		}
		// Only a track event can change that track's linger. Route-wide transitions
		// leave parked tracks alone, so they need no deadline-index scan.
		let touched = match &event {
			Event::TrackAssigned { track, .. }
			| Event::TrackInfo { track, .. }
			| Event::TrackEnded { track, .. }
			| Event::Wanted { track }
			| Event::Unwanted { track, .. }
			| Event::Forgotten { track }
			| Event::Lagged { track }
			| Event::Quiet { track } => Some(track.clone()),
			_ => None,
		};
		let before = touched.as_ref().and_then(|name| self.parked_at(name));
		// A track's event changes only that track's standby; any other may change every one.
		let scope = touched.clone();
		match event {
			Event::Selected {
				best,
				serving_closing,
				superseded,
			} => self.selected(best, serving_closing, superseded, &mut actions),
			Event::Resolved { route, result } => self.resolved(route, result, &mut actions),
			Event::SourceClosed { source } => self.source_closed(source, &mut actions),
			// A fresh logical track, even under a name served before: an earlier
			// verdict and metadata belonged to that request, and a later one asks
			// afresh. Unread until a reader shows up, so a lookup whose reader left
			// early is forgotten too.
			Event::TrackAssigned { track, now } => {
				let replaced = self.tracks.insert(
					track,
					Track {
						state: TrackState::Parked { since: now },
						refused: HashSet::new(),
						shunned: BTreeSet::new(),
						refusal: None,
						lost: None,
						closed: None,
						wanted: false,
						ended: None,
						draining: None,
						stranded: None,
						detour: None,
						demoted: BTreeSet::new(),
						explore: 0,
						watching: None,
						needs: Vec::new(),
					},
				);
				if let Some(replaced) = replaced {
					self.release(replaced.needs, &mut actions);
				}
			}
			Event::TrackInfo {
				track,
				source,
				closing,
				result,
				retry,
			} => self.track_info(track, source, closing, result.map_err(|err| (err, retry)), &mut actions),
			Event::TrackEnded {
				track,
				source,
				closing,
				result,
				delivered,
			} => self.track_ended(track, source, closing, result, delivered, &mut actions),
			Event::Wanted { track } => self.wanted(track, &mut actions),
			Event::Unwanted { track, now } => self.unwanted(track, now, &mut actions),
			Event::Deadline { now } => self.deadline(now, &mut actions),
			// Its metadata goes too, so a peer naming endless tracks grows nothing.
			Event::Forgotten { track } => {
				if let Some(forgotten) = self.tracks.remove(&track) {
					self.release(forgotten.needs, &mut actions);
				}
				self.info.remove(&track);
			}
			Event::Held => {
				self.held = true;
				self.retiring = false;
			}
			Event::Unheld => self.held = false,
			// Ended here, not by a source: nothing failed.
			Event::Retired => self.end(Error::Stream(crate::StreamError::Cancel), &mut actions),
			Event::Closed => self.end(Error::Closed, &mut actions),
			Event::Alternates { routes } => self.set_alternates(routes, &mut actions),
			Event::AlternateResolved { route, result } => self.alternate_resolved(route, result, &mut actions),
			Event::Lagged { track } => self.lagged(track, &mut actions),
			Event::Quiet { track: name } => {
				// The next alternate takes the standby, with doubled patience: the sync below
				// opens a fresh one, on the same route if it is the only one, which resubscribes
				// a feed that ended.
				if let Some(track) = self.tracks.get_mut(&name)
					&& track.watching.take().is_some()
				{
					track.explore = track.explore.saturating_add(1);
					actions.push(Action::Unwatch { track: name });
				}
			}
		}
		if let Some(name) = touched {
			let after = self.parked_at(&name);
			if before != after {
				if let Some(at) = before {
					self.parked.remove(&(at, name.clone()));
				}
				if let Some(at) = after {
					self.parked.insert((at, name));
				}
			}
		}
		if self.standby && !self.ended {
			self.sync_standbys(scope.as_ref(), &mut actions);
		}
		#[cfg(test)]
		if !self.ended {
			self.assert_standbys();
		}
		if !self.ended {
			let at = self.next_deadline();
			if at != self.armed {
				self.armed = at;
				actions.push(Action::Arm { at });
			}
			if !self.retiring && self.idle() {
				self.retiring = true;
				actions.push(Action::Retire);
			}
		}
		actions
	}

	/// Whether nothing needs the front: no track is left, even a lingering one, no
	/// consumer holds its broadcast, and it serves from a source or asks a route for one.
	/// Ending one that asks drops its request, so the route's claimant learns nobody waits.
	fn idle(&self) -> bool {
		!self.held && self.tracks.is_empty() && (self.serving.is_some() || self.upstream.is_some())
	}

	fn selected(
		&mut self,
		best: Option<Candidate>,
		serving_closing: bool,
		superseded: bool,
		actions: &mut Vec<Action>,
	) {
		if self.serving.is_some() {
			self.serving_closing = serving_closing;
		}
		self.superseded = superseded;
		let serving_route = self.serving.map(|(_, serving)| serving.route);
		match best {
			// The serving route is still the best one. The table moved, which is the
			// evidence a track it lost waits for: ask it again, as for a track that waited
			// on a switch given up on, however that switch ended (a refused request clears
			// `upstream` before it reselects). Unless another identity won the path: the
			// route's refusal is then final, and its requester resolves the winner anew.
			Some(candidate) if Some(candidate.route) == serving_route => {
				self.upstream = None;
				if self.claim_lost() {
					self.refuse_stranded(actions);
				}
				self.unstrand(actions);
				self.redispatch_idle(actions);
			}
			// Already asking through it.
			Some(candidate) if self.upstream.is_some_and(|upstream| upstream.route == candidate.route) => {}
			// A better (or replacement) route: request through it.
			Some(candidate) => {
				self.upstream = Some(candidate);
				actions.push(Action::Request { route: candidate.route });
			}
			// Nothing serves the path yet, but a claim it lost may still come back on a detour.
			None if self.waiting() => self.upstream = None,
			// Nothing serves the path: the front is over, even with a live source. Its
			// route left the table and nothing replaced it, so it serves nobody new;
			// a later announcement gets a fresh front.
			None => {
				self.upstream = None;
				self.end(Error::Stream(crate::StreamError::Unroutable), actions);
			}
		}
	}

	fn resolved(&mut self, route: u64, result: Result<u64, Refusal>, actions: &mut Vec<Action>) {
		let Some(upstream) = self.upstream.filter(|upstream| upstream.route == route) else {
			// A source for a request we no longer want: let it go.
			if let Ok(source) = result {
				actions.push(Action::Detach { source, drain: false });
			}
			return;
		};
		match result {
			Ok(source) => {
				self.upstream = None;
				self.attach(source, upstream, actions);
			}
			// The route retracted or was beaten before serving: the table already
			// reflects it, so the next selection asks the new winner. Its own error
			// is moot, so a front left with nothing reports the path unroutable.
			Err(Refusal { standing: false, .. }) => {
				self.upstream = None;
				actions.push(Action::Reselect);
			}
			// The winning route's answer is final, even while another source serves:
			// asking a sibling or a shorter prefix instead would turn one refusal into
			// a request per candidate.
			// A closed source's error gives way to it too: the route's answer is its own verdict.
			Err(Refusal { err, standing: true }) => {
				self.upstream = None;
				for track in self.tracks.values_mut() {
					track.closed = None;
				}
				self.end(err, actions);
			}
		}
	}

	fn attach(&mut self, source: u64, candidate: Candidate, actions: &mut Vec<Action>) {
		if let Some((old, _)) = self.serving.take() {
			actions.push(Action::Detach {
				source: old,
				drain: false,
			});
		}
		// A track a standby moved stays on its detour while the new route is one it moved off
		// or the one it moved to. Any other beat them both, so it joins the rest.
		for track in self.tracks.values_mut() {
			if track
				.detour
				.is_some_and(|detour| detour != candidate.route && !track.demoted.contains(&candidate.route))
			{
				track.detour = None;
			}
		}
		// Every copy is from an older source, including one a track still drains from a
		// source the previous one replaced.
		self.drain_copies(false);
		self.serving = Some((source, candidate));
		self.serving_closing = false;
		if !self.resolved {
			self.resolved = true;
			actions.push(Action::Resolve);
		}
		// A read track is never parked, so idle is the only state to re-query. A finished
		// one keeps its state, lingering as before, while a read on it follows the source.
		for (name, track) in &mut self.tracks {
			match track.ended {
				None if track.wanted && track.state == TrackState::Idle => {
					// A kept detour asks its alternate, unless that refused the track.
					let alternate = (track.detour)
						.filter(|route| !track.shunned.contains(route))
						.and_then(|route| match self.held_alternates.get(&route) {
							Some(Alternate::Attached { source }) => Some(*source),
							_ => None,
						});
					if alternate.is_none() && track.detour.take().is_some() {
						track.demoted.clear();
					}
					let source = alternate.unwrap_or(source);
					track.state = TrackState::Querying { source };
					actions.push(Action::Query {
						track: name.clone(),
						source,
					});
				}
				Some(Ended::Finished) => actions.push(Action::Reroute {
					track: name.clone(),
					source,
				}),
				_ => {}
			}
		}
	}

	fn source_closed(&mut self, source: u64, actions: &mut Vec<Action>) {
		if let Some(route) = self.alternate_route(source) {
			self.drop_alternate(route, true, actions);
			return;
		}
		let Some((serving, candidate)) = self.serving else {
			return;
		};
		if serving != source {
			return;
		}
		// A standing route can outlive the source it produced. Asking it again
		// would re-request the broadcast that just ended; another route may still
		// resume it.
		self.excluded.insert(candidate.route);
		if candidate.claim {
			self.orphans.insert(candidate.route);
		}
		self.serving = None;
		self.serving_closing = false;
		actions.push(Action::Detach { source, drain: true });
		self.drain_copies(true);
		actions.push(Action::Reselect);
	}

	/// The serving source is going: a spliced copy keeps feeding its track (readers read it
	/// until a replacement's is spliced, or it runs out), and one still being asked for is
	/// kept while that source can still answer, until a replacement attaches.
	fn drain_copies(&mut self, keep_queries: bool) {
		for track in self.tracks.values_mut() {
			// A detour reads an alternate's source, which stays.
			if track.detour.is_some() {
				continue;
			}
			match track.state {
				TrackState::Spliced { source } => {
					track.draining = Some(source);
					track.state = TrackState::Idle;
				}
				TrackState::Querying { .. } if !keep_queries => track.state = TrackState::Idle,
				TrackState::Querying { .. } => {}
				TrackState::Idle | TrackState::Parked { .. } => {}
			}
		}
	}

	fn track_info(
		&mut self,
		name: track::Key,
		source: u64,
		closing: bool,
		result: Result<track::Info, (Error, Option<Duration>)>,
		actions: &mut Vec<Action>,
	) {
		if self.alternate_route(source).is_some() {
			self.alternate_info(name, source, closing, result.map_err(|(err, _)| err), actions);
			return;
		}
		let serving = self.serving.is_some_and(|(serving, _)| serving == source);
		let strands = self.strands();
		let claim_lost = self.claim_lost();
		// A replacement already pending reroutes the finished track once it attaches.
		let concludes = claim_lost && self.upstream.is_none();
		let Some(track) = self.tracks.get_mut(&name) else {
			return;
		};
		// A rerouted copy of a finished track joins its reads only from the serving source,
		// and only with the same metadata. The serving source refusing it is its verdict, as
		// for an open track, so a read whose route dies fails rather than wait for another.
		// A closing source's answer or a lost route's is none: its replacement is asked.
		if track.ended == Some(Ended::Finished) {
			if !serving {
				return;
			}
			let verdict = match result {
				Ok(info) if self.info.get(&name) == Some(&info) => Ok(()),
				Ok(_) => Err(Error::Stream(crate::StreamError::NotSupported)),
				Err((err, _)) => Err(err),
			};
			match verdict {
				Ok(()) => {
					track.stranded = None;
					actions.push(Action::Splice { track: name, source });
				}
				Err(_) if closing => {}
				// The route lost it: ask again once the table moves, as for an open track. A
				// local or minted route's word is the verdict, as it is there, and a claim that
				// lost the path has the last word unless a replacement is on its way.
				Err(err) if err.unroutable() && strands && !concludes => track.stranded = Some(source),
				Err(_) => {
					track.ended = Some(Ended::Concluded);
					actions.push(Action::Conclude { track: name });
				}
			}
			return;
		}
		if track.state != (TrackState::Querying { source }) {
			return;
		}
		let verdict = match result {
			// A copy of the same identity claims identical content, so any difference
			// in its metadata is refused rather than reinterpreted.
			Ok(info) => match self.info.get(&name) {
				Some(expected) if *expected != info => Err((Error::Stream(crate::StreamError::NotSupported), None)),
				Some(_) => Ok(()),
				None => {
					self.info.insert(name.clone(), info);
					Ok(())
				}
			},
			Err(refusal) => Err(refusal),
		};
		match verdict {
			Ok(()) => {
				track.draining = None;
				track.lost = None;
				track.closed = None;
				track.stranded = None;
				track.state = TrackState::Spliced { source };
				actions.push(Action::Splice {
					track: name.clone(),
					source,
				});
			}
			Err(refusal) => self.refuse(name, source, closing, refusal, actions),
		}
	}

	fn track_ended(
		&mut self,
		name: track::Key,
		source: u64,
		closing: bool,
		result: Result<(), Error>,
		delivered: bool,
		actions: &mut Vec<Action>,
	) {
		if self.alternate_route(source).is_some()
			&& self
				.tracks
				.get(&name)
				.is_some_and(|track| track.state == TrackState::Spliced { source })
		{
			self.alternate_ended(name, source, closing, result, delivered, actions);
			return;
		}
		let strands = self.strands();
		let serving = self.serving.map(|(serving, _)| serving);
		// Nothing serves or is being asked, but a claim the front lost may still resume it.
		let waiting = serving.is_none() && self.upstream.is_none() && self.waiting();
		let Some(track) = self.tracks.get_mut(&name) else {
			return;
		};
		let spliced = track.state == (TrackState::Spliced { source });
		// A copy the closed source answered after its close: neither served nor drained.
		let late = serving != Some(source) && track.draining != Some(source);
		// A track finishing on a copy other than the serving source's asks that source for
		// one anew, since finishing lets go of a query in flight: the group reads still
		// holding the track continue from it, as after a later source change.
		let reroute = serving.filter(|serving| track.state != (TrackState::Spliced { source: *serving }));
		let finish = |name: track::Key, actions: &mut Vec<Action>| {
			actions.push(Action::Finish { track: name.clone() });
			if let Some(source) = reroute {
				actions.push(Action::Reroute { track: name, source });
			}
		};
		if track.draining == Some(source) {
			track.draining = None;
			// Every source of a front serves one broadcast, so a copy that completed ends
			// the track whoever serves it now. One that failed leaves the track to the
			// serving source.
			if result.is_ok() && track.ended.is_none() {
				track.state = TrackState::Idle;
				track.ended = Some(Ended::Finished);
				finish(name, actions);
				return;
			}
			if !spliced {
				// The source closed under the copy and nothing serves yet: what the copy died
				// of is what ends the track, unless a route the front waits on resumes it.
				if let Err(err) = result
					&& serving.is_none()
					&& track.ended.is_none()
				{
					track.closed.get_or_insert(err);
				}
				return;
			}
		}
		if !spliced {
			return;
		}
		match result {
			// Over for good: readers drain what it delivered, and it is forgotten
			// once unread for the linger, like any other track.
			Ok(()) => {
				track.state = TrackState::Idle;
				track.ended = Some(Ended::Finished);
				finish(name, actions);
			}
			// Died mid-serve after delivering from the same identity: normal failover,
			// re-splice at the first missing group from the serving source, or from the
			// route a switch already under way moves to, whatever the error, since the
			// route it leaves may be what failed. A copy still read from a source that
			// closed during the switch has no serving source to judge the identity by, so
			// the route the switch asks speaks for it. What that copy died of is no
			// serving copy's loss: the route's answer is its own verdict, as while waiting.
			Err(err)
				if delivered
					&& (err.transient() || self.upstream.is_some())
					&& (self.serving.map(|(_, candidate)| candidate))
						.or(self.upstream)
						.is_some_and(|candidate| candidate.carried) =>
			{
				track.state = TrackState::Idle;
				if late {
					track.closed.get_or_insert(err);
				} else {
					track.lost = Some(err);
				}
				self.fail_over(name, actions);
			}
			// A copy the closed source answered after its close died while the front waits on
			// the claim it served: as for a draining copy, what it died of ends the track
			// unless a session that serves the claim next resumes it.
			Err(err) if delivered && waiting => {
				track.state = TrackState::Idle;
				track.closed.get_or_insert(err);
			}
			// The route lost the content, which another route of the identity continues:
			// wait for one rather than ask this route again, which can only refuse. A copy
			// drained from a replaced source leaves the track to the serving one.
			Err(err) if delivered && err.unroutable() && strands => {
				track.state = TrackState::Idle;
				track.lost = Some(err);
				if self.serving.is_some_and(|(serving, _)| serving == source) {
					track.stranded = Some(source);
				} else {
					self.redispatch(name, actions);
				}
			}
			// A content verdict survives every copy. Under a minted identity, even a route
			// failure cannot be retried against the same content.
			Err(err) if delivered => {
				track.state = TrackState::Idle;
				track.ended = Some(Ended::Aborted);
				actions.push(Action::Abort {
					track: name,
					err,
					retry: None,
				});
			}
			// Died before producing anything: a refusal.
			Err(err) => self.refuse(name, source, closing, (err, None), actions),
		}
	}

	/// Record that `source` will not serve `name`, then either ask another
	/// source or, when the serving source itself refused, abort the track.
	fn refuse(
		&mut self,
		name: track::Key,
		source: u64,
		closing: bool,
		refusal: (Error, Option<Duration>),
		actions: &mut Vec<Action>,
	) {
		let strands = self.strands();
		let claim_lost = self.claim_lost();
		let serving = self.serving.is_some_and(|(serving, _)| serving == source);
		// A draining copy read again is read from its own route.
		let back = (self.tracks.get(&name))
			.and_then(|track| track.draining)
			.and_then(|draining| self.alternate_route(draining));
		let track = self.tracks.get_mut(&name).expect("refusing a known track");
		track.state = TrackState::Idle;
		// A closing source's answer is not a verdict: it is on its way out and its
		// replacement is asked afresh. It is still what ended the track if nothing replaces
		// the source, unless an earlier loss did.
		if closing {
			track.lost.get_or_insert(refusal.0);
			return;
		}
		// A route that lost the content says nothing of the track: wait for another of its
		// identity, keeping a draining copy meanwhile. A replaced source's loss leaves the
		// track to the serving one, whose own answer stands.
		// Unless the claim's identity lost the path: a claim's refusal is final, and nothing
		// else of the identity answers for it. A track that delivered still waits, as
		// [`Self::refuse_stranded`] leaves it.
		if refusal.0.unroutable() && strands && !(claim_lost && serving && track.lost.is_none()) {
			if let Some(draining) = track.draining {
				track.state = TrackState::Spliced { source: draining };
				track.detour = back;
			} else if !serving {
				self.redispatch(name, actions);
				return;
			}
			if serving {
				track.stranded = Some(source);
				// Kept for the track's end, should the route's identity lose the path.
				track.refusal = Some(refusal);
			}
			return;
		}
		track.refused.insert(source);
		track.refusal = Some(match track.lost.take() {
			Some(lost) => (lost, None),
			None => refusal,
		});
		// A source being replaced still serves it: keep reading that copy, and the
		// refusal stands once it runs out.
		if let Some(draining) = track.draining {
			track.state = TrackState::Spliced { source: draining };
			track.detour = back;
			return;
		}
		self.fail_over(name, actions);
	}

	/// A copy of `name` failed: while a switch to another route is under way, the
	/// track waits for it, and [`Self::attach`] asks the new source, since the failure
	/// may be the route the switch leaves; otherwise the serving source is asked again.
	fn fail_over(&mut self, name: track::Key, actions: &mut Vec<Action>) {
		if self.upstream.is_none() {
			self.redispatch(name, actions);
		}
	}

	/// [`Self::redispatch`] every idle track.
	fn redispatch_idle(&mut self, actions: &mut Vec<Action>) {
		let idle: Vec<track::Key> = (self.tracks.iter())
			.filter(|(_, track)| track.state == TrackState::Idle)
			.map(|(name, _)| name.clone())
			.collect();
		for name in idle {
			self.redispatch(name, actions);
		}
	}

	/// Splice `name` from the serving source if it can serve it, or abort the
	/// track once the serving source has refused it: refusals are never
	/// retried, and no other source will be asked while this one serves.
	fn redispatch(&mut self, name: track::Key, actions: &mut Vec<Action>) {
		let Some((serving, _)) = self.serving else {
			return;
		};
		// A detour reads its alternate's source. One whose alternate is gone, or refused the
		// track, returns to the serving source, which judges the track.
		let track = self.tracks.get(&name).expect("dispatching a known track");
		let alternate = (track.detour)
			.filter(|route| !track.shunned.contains(route))
			.and_then(|route| self.alternate_source(route));
		let track = self.tracks.get_mut(&name).expect("dispatching a known track");
		let source = match alternate {
			Some(source) => source,
			None => {
				if track.detour.take().is_some() {
					track.demoted.clear();
				}
				serving
			}
		};
		if !track.wanted || track.ended.is_some() || track.state != TrackState::Idle || track.stranded == Some(source) {
			return;
		}
		if track.refused.contains(&source) {
			let (err, retry) = track
				.refusal
				.clone()
				.unwrap_or((Error::Stream(crate::StreamError::NotFound), None));
			track.ended = Some(Ended::Aborted);
			actions.push(Action::Abort {
				track: name,
				err,
				retry,
			});
			return;
		}
		if self.serving_closing && source == serving {
			return;
		}
		track.state = TrackState::Querying { source };
		actions.push(Action::Query { track: name, source });
	}

	/// Whether an unroutable end from the serving source judges its route rather than the
	/// track, so the track waits for the table to move. Only a received route can be stale:
	/// a local publisher's word is the track's verdict, and no news about it is in flight. A
	/// minted identity has no other route to wait for.
	fn strands(&self) -> bool {
		self.serving
			.is_some_and(|(_, candidate)| candidate.carried && !candidate.local)
	}

	/// Whether the serving source is a claim whose identity lost the path: its refusal is
	/// final, since the draft never retries a claim's refusal on another route, and the
	/// winner's requesters resolve it on a front of their own.
	fn claim_lost(&self) -> bool {
		self.superseded && self.serving.is_some_and(|(_, candidate)| candidate.claim)
	}

	/// End every track the serving claim refused as unroutable, now that its identity lost
	/// the path: the refusal stands, as a route's answer does when nothing can overtake it.
	/// One still read from a draining copy reads on, and ends when that runs out. A track that
	/// delivered from the identity before its route lost it, or finished, is asked once more
	/// by [`Self::unstrand`], and ends on that answer.
	fn refuse_stranded(&mut self, actions: &mut Vec<Action>) {
		let Some((source, _)) = self.serving else {
			return;
		};
		let mut idle = Vec::new();
		for (name, track) in &mut self.tracks {
			if track.stranded != Some(source) || track.lost.is_some() || track.ended.is_some() {
				continue;
			}
			track.stranded = None;
			track.refused.insert(source);
			track
				.refusal
				.get_or_insert((Error::Stream(crate::StreamError::Unroutable), None));
			if track.state == TrackState::Idle {
				idle.push(name.clone());
			}
		}
		for name in idle {
			self.redispatch(name, actions);
		}
	}

	/// Ask the serving source again for every track it lost as unroutable. One still read from
	/// a draining copy keeps reading it until the answer, as during any handover.
	fn unstrand(&mut self, actions: &mut Vec<Action>) {
		let Some((source, _)) = self.serving else {
			return;
		};
		let mut idle = Vec::new();
		for (name, track) in &mut self.tracks {
			if track.stranded != Some(source) {
				continue;
			}
			track.stranded = None;
			match track.state {
				TrackState::Spliced { source: draining }
					if track.draining == Some(draining)
						&& track.wanted && track.ended.is_none()
						&& !self.serving_closing =>
				{
					track.state = TrackState::Querying { source };
					actions.push(Action::Query {
						track: name.clone(),
						source,
					});
				}
				// A finished track asks for a rerouted copy anew; its state stays as it lingers.
				_ if track.ended == Some(Ended::Finished) => {
					if !self.serving_closing {
						actions.push(Action::Reroute {
							track: name.clone(),
							source,
						});
					}
				}
				_ => idle.push(name.clone()),
			}
		}
		for name in idle {
			self.redispatch(name, actions);
		}
	}

	/// The alternate route whose source is `source`, if it is one.
	fn alternate_route(&self, source: u64) -> Option<u64> {
		(self.held_alternates.iter())
			.find_map(|(route, held)| (*held == Alternate::Attached { source }).then_some(*route))
	}

	/// The source held on the alternate `route`, once it attached.
	fn alternate_source(&self, route: u64) -> Option<u64> {
		match self.held_alternates.get(&route) {
			Some(Alternate::Attached { source }) => Some(*source),
			_ => None,
		}
	}

	/// The source `track` reads from now: its detour's alternate, or the serving source.
	fn track_source(&self, track: &Track) -> Option<u64> {
		match track.detour {
			Some(route) => self.alternate_source(route),
			None => self.serving(),
		}
	}

	/// The route `track` keeps a standby on: the best route of the identity other than the one
	/// it reads, past those whose source refused it, moved on once per [`Event::Quiet`]. A
	/// track that moved off the serving route watches it like any other. A route it moved off
	/// comes last, never excluded: comparison alone keeps the track where it is while the route
	/// it reads delivers, and a track whose new route stalls too can still move back. Only a
	/// read payload track has one, while a serving source stands: a metadata reader never
	/// branches into standbys of its own. The driver subscribes the standby only while the
	/// track has a payload subscription or waits on its first copy, so a relay whose only
	/// reader of the track is a downstream standby, which holds the track for its info alone,
	/// subscribes none once that copy answers.
	fn standby_route(&self, name: &track::Key, track: &Track) -> Option<u64> {
		if !self.standby || name.meta || !track.wanted || track.ended.is_some() || self.serving_closing {
			return None;
		}
		let serving = self.serving_route()?;
		let reading = track.detour.unwrap_or(serving);
		let (fresh, demoted): (Vec<u64>, Vec<u64>) = std::iter::once(serving)
			.chain((self.alternates.iter().map(|candidate| candidate.route)).filter(|route| *route != serving))
			.filter(|route| *route != reading && !track.shunned.contains(route))
			.filter(|route| self.held_alternates.get(route) != Some(&Alternate::Spent))
			.partition(|route| !track.demoted.contains(route));
		let candidates: Vec<u64> = fresh.into_iter().chain(demoted).collect();
		let index = usize::try_from(track.explore).unwrap_or(usize::MAX) % candidates.len().max(1);
		candidates.get(index).copied()
	}

	/// What `track`'s standby watches: its route, and that route's source once attached, while
	/// the track reads or asks the source it should. One asking compares what the route it
	/// asks has not answered with what the standby's route already reports.
	fn watch_for(&self, name: &track::Key, track: &Track) -> Option<(u64, Option<u64>)> {
		let route = self.standby_route(name, track)?;
		let reading = self.track_source(track)?;
		match track.state {
			TrackState::Spliced { source } | TrackState::Querying { source } if source == reading => {
				Some((route, self.alternate_source(route)))
			}
			_ => None,
		}
	}

	/// The alternate routes `track` uses: the one it moved to, until it ends, even unread, so a
	/// returning reader asks it again; those of the copies it asks, reads, or drains; and its
	/// standby's.
	fn track_needs(&self, name: &track::Key, track: &Track) -> Vec<u64> {
		let asked = match track.state {
			TrackState::Querying { source } | TrackState::Spliced { source } => Some(source),
			TrackState::Idle | TrackState::Parked { .. } => None,
		};
		let mut needs: Vec<u64> = (track.detour.filter(|_| track.ended.is_none()))
			.into_iter()
			.chain((asked.into_iter().chain(track.draining)).filter_map(|source| self.alternate_route(source)))
			.chain(self.standby_route(name, track))
			.collect();
		needs.sort_unstable();
		needs.dedup();
		needs
	}

	/// Take the routes of the identity other than the best. An alternate gone from them is let
	/// go, its detours returning to the serving source, and a route no longer standing is no
	/// longer demoted nor shunned.
	fn set_alternates(&mut self, routes: Vec<Candidate>, actions: &mut Vec<Action>) {
		self.alternates = routes;
		let standing: BTreeSet<u64> = (self.alternates.iter().map(|candidate| candidate.route))
			.chain(self.serving_route())
			.collect();
		let gone: Vec<u64> = (self.held_alternates.keys())
			.filter(|route| !standing.contains(route))
			.copied()
			.collect();
		for route in gone {
			self.drop_alternate(route, false, actions);
			self.held_alternates.remove(&route);
		}
		for track in self.tracks.values_mut() {
			track.demoted.retain(|route| standing.contains(route));
			track.shunned.retain(|route| standing.contains(route));
		}
	}

	fn alternate_resolved(&mut self, route: u64, result: Result<u64, Error>, actions: &mut Vec<Action>) {
		if !self.asking_alternate(route) {
			// An answer nothing waits on any more: let it go.
			if let Ok(source) = result {
				actions.push(Action::Detach { source, drain: false });
			}
			return;
		}
		let held = match result {
			Ok(source) => Alternate::Attached { source },
			// Refused: a standby moves on to the next alternate, if there is one.
			Err(_) => Alternate::Spent,
		};
		self.held_alternates.insert(route, held);
	}

	/// `name`'s copy lags its standby, or the source it asks has not answered what the standby
	/// reports: move the track alone to the alternate the standby watches, from its first
	/// missing frame, the way a better route takes over. The copy it reads keeps serving until
	/// the alternate's answers, and its route serves the track again only once the alternate
	/// stops.
	fn lagged(&mut self, name: track::Key, actions: &mut Vec<Action>) {
		let Some(track) = self.tracks.get(&name) else {
			return;
		};
		let active = self.track_source(track);
		let from = track.detour.or(self.serving_route());
		let track = self.tracks.get_mut(&name).expect("looked up above");
		// The driver's standby fires once: whatever happens here, the next sync opens a fresh
		// one where one still belongs.
		let Some((route, watched)) = track.watching.take() else {
			return;
		};
		actions.push(Action::Unwatch { track: name.clone() });
		let (Some(source), Some(active), Some(from)) = (watched, active, from) else {
			return;
		};
		let reading = match track.state {
			TrackState::Spliced { source } | TrackState::Querying { source } => source == active,
			TrackState::Idle | TrackState::Parked { .. } => false,
		};
		if !track.wanted
			|| track.ended.is_some()
			|| !reading
			|| self.held_alternates.get(&route) != Some(&Alternate::Attached { source })
		{
			return;
		}
		// A copy it reads keeps serving until the alternate's answers; one it only asks for is
		// abandoned, keeping whatever copy already drains.
		if let TrackState::Spliced { source: spliced } = track.state {
			track.draining = Some(spliced);
		}
		// A route it moves back to, on the same evidence, is demoted no longer.
		track.demoted.remove(&route);
		track.demoted.insert(from);
		track.detour = Some(route);
		track.explore = 0;
		track.state = TrackState::Querying { source };
		actions.push(Action::Query { track: name, source });
	}

	/// An alternate's answer for the track a standby moved to it: splice it, or, if it refused
	/// or differs, return to the copy the track left.
	fn alternate_info(
		&mut self,
		name: track::Key,
		source: u64,
		closing: bool,
		result: Result<track::Info, Error>,
		actions: &mut Vec<Action>,
	) {
		let expected = self.info.get(&name).cloned();
		let Some(track) = self.tracks.get_mut(&name) else {
			return;
		};
		if track.ended.is_some() || track.state != (TrackState::Querying { source }) {
			return;
		}
		match result {
			Ok(info) if !closing && expected.is_none_or(|expected| expected == info) => {
				self.info.entry(name.clone()).or_insert(info);
				track.draining = None;
				track.lost = None;
				track.closed = None;
				track.stranded = None;
				track.state = TrackState::Spliced { source };
				actions.push(Action::Splice { track: name, source });
			}
			_ => self.revert(name, source, actions),
		}
	}

	/// The alternate copy a detoured track reads ended. A completed copy finishes the track,
	/// and a content verdict aborts it, as from any copy of the identity; a transient loss asks
	/// the alternate again. Any other end judges the route, not the track: it returns to the
	/// serving source, which judges it.
	fn alternate_ended(
		&mut self,
		name: track::Key,
		source: u64,
		closing: bool,
		result: Result<(), Error>,
		delivered: bool,
		actions: &mut Vec<Action>,
	) {
		let serving = self.serving();
		let route = self.alternate_route(source);
		let track = self.tracks.get_mut(&name).expect("an alternate copy of a known track");
		track.state = TrackState::Idle;
		match result {
			Ok(()) => {
				track.ended = Some(Ended::Finished);
				actions.push(Action::Finish { track: name.clone() });
				if let Some(serving) = serving {
					actions.push(Action::Reroute {
						track: name,
						source: serving,
					});
				}
			}
			Err(err) if delivered && !closing && err.transient() => {
				track.lost = Some(err);
				self.redispatch(name, actions);
			}
			Err(err) if delivered && !err.transient() && !err.unroutable() => {
				track.ended = Some(Ended::Aborted);
				actions.push(Action::Abort {
					track: name,
					err,
					retry: None,
				});
			}
			Err(_) => {
				track.shunned.extend(route);
				track.detour = None;
				track.demoted.clear();
				self.redispatch(name, actions);
			}
		}
	}

	/// A move to `source`, an alternate's, failed before its copy served: the copy the track
	/// left keeps serving, its route is no longer demoted, and the route of `source` is not
	/// asked again.
	fn revert(&mut self, name: track::Key, source: u64, actions: &mut Vec<Action>) {
		let route = self.alternate_route(source);
		let track = self.tracks.get(&name).expect("reverting a known track");
		let back = track.draining.map(|draining| self.alternate_route(draining));
		let serving = self.serving;
		let track = self.tracks.get_mut(&name).expect("reverting a known track");
		track.shunned.extend(route);
		match (track.draining, back) {
			(Some(draining), Some(back)) => {
				track.state = TrackState::Spliced { source: draining };
				track.detour = back;
				// Read again as the copy of its route; a detached one still runs out.
				if back.is_some() || serving.is_some_and(|(serving, _)| serving == draining) {
					track.draining = None;
				}
				if let Some(route) = back.or(serving.map(|(_, candidate)| candidate.route)) {
					track.demoted.remove(&route);
				}
			}
			_ => {
				track.state = TrackState::Idle;
				track.detour = None;
				track.demoted.clear();
				self.redispatch(name, actions);
			}
		}
	}

	/// Let go of the alternate `route`: its source closed (`spent`, so it is not asked again
	/// while it stays an alternate) or nothing uses it. Tracks it served return to the copy they
	/// left or the serving source, the route they moved to having stopped, and standbys on it
	/// close.
	fn drop_alternate(&mut self, route: u64, spent: bool, actions: &mut Vec<Action>) {
		let held = match spent {
			true => self.held_alternates.insert(route, Alternate::Spent),
			false => self.held_alternates.remove(&route),
		};
		let Some(Alternate::Attached { source }) = held else {
			return;
		};
		// A move still asking it is dropped below, so nothing waits on its queries.
		actions.push(Action::Detach { source, drain: false });
		// The routes of the alternate copies a track may return to.
		let routes: BTreeMap<u64, u64> = (self.held_alternates.iter())
			.filter_map(|(route, held)| match held {
				Alternate::Attached { source } => Some((*source, *route)),
				Alternate::Asking | Alternate::Spent => None,
			})
			.collect();
		let serving = self.serving();
		let mut idle = Vec::new();
		for (name, track) in &mut self.tracks {
			if track.watching.is_some_and(|(_, watched)| watched == Some(source)) {
				track.watching = None;
				actions.push(Action::Unwatch { track: name.clone() });
			}
			if track.detour != Some(route) {
				continue;
			}
			track.detour = None;
			track.demoted.clear();
			match track.state {
				TrackState::Spliced { source: spliced } if spliced == source => {
					track.draining = Some(source);
					track.state = TrackState::Idle;
					idle.push(name.clone());
				}
				// A move in flight: the copy it left still serves, from its own route, and the
				// serving source is asked again once that is all there is.
				TrackState::Querying { source: asked } if asked == source => match track.draining {
					Some(draining) => {
						track.state = TrackState::Spliced { source: draining };
						track.detour = routes.get(&draining).copied();
						if track.detour.is_some() || serving == Some(draining) {
							track.draining = None;
						}
					}
					None => {
						track.state = TrackState::Idle;
						idle.push(name.clone());
					}
				},
				_ => {}
			}
		}
		for name in idle {
			self.redispatch(name, actions);
		}
	}

	/// Bring standbys and alternates in line with the tracks in scope, `only` one or all: each
	/// read payload track watches its standby's alternate while it reads or asks the source it
	/// should, and the front holds a source on exactly the alternate routes a track uses. Every
	/// use is counted before any is let go, so a route moving between tracks stays held.
	fn sync_standbys(&mut self, only: Option<&track::Key>, actions: &mut Vec<Action>) {
		let names: Vec<track::Key> = match only {
			Some(name) => vec![name.clone()],
			None => self.tracks.keys().cloned().collect(),
		};
		let mut released = Vec::new();
		for name in names {
			let Some(track) = self.tracks.get(&name) else {
				continue;
			};
			let needs = self.track_needs(&name, track);
			let want = self.watch_for(&name, track);
			let track = self.tracks.get_mut(&name).expect("looked up above");
			if track.watching != want {
				track.watching = want;
				actions.push(match want {
					Some((_, source)) => Action::Watch {
						track: name,
						source,
						patience: track.explore,
					},
					None => Action::Unwatch { track: name },
				});
			}
			for route in &needs {
				*self.uses.entry(*route).or_default() += 1;
				if !self.held_alternates.contains_key(route) {
					self.held_alternates.insert(*route, Alternate::Asking);
					actions.push(Action::RequestAlternate { route: *route });
				}
			}
			released.extend(std::mem::replace(&mut track.needs, needs));
		}
		self.release(released, actions);
	}

	/// Let go of a use of each of `routes`, dropping an alternate no track uses any more.
	fn release(&mut self, routes: Vec<u64>, actions: &mut Vec<Action>) {
		for route in routes {
			let Some(uses) = self.uses.get_mut(&route) else {
				debug_assert!(false, "released route {route} was never used");
				continue;
			};
			*uses -= 1;
			if *uses > 0 {
				continue;
			}
			self.uses.remove(&route);
			if self
				.held_alternates
				.get(&route)
				.is_some_and(|held| *held != Alternate::Spent)
			{
				self.drop_alternate(route, false, actions);
			}
		}
	}

	/// Each track's counted uses are what it uses now, each used route is held, and a track
	/// asking or reading a source does so on that source's route.
	#[cfg(test)]
	fn assert_standbys(&self) {
		let mut uses = BTreeMap::new();
		for (name, track) in &self.tracks {
			assert_eq!(track.needs, self.track_needs(name, track), "{name:?} uses stale routes");
			for route in &track.needs {
				*uses.entry(*route).or_insert(0) += 1;
				assert!(
					matches!(
						self.held_alternates.get(route),
						Some(Alternate::Asking | Alternate::Attached { .. })
					),
					"{name:?} uses route {route}, which is not held",
				);
			}
			if let TrackState::Querying { source } | TrackState::Spliced { source } = track.state {
				if let Some(route) = self.alternate_route(source) {
					assert_eq!(track.detour, Some(route), "{name:?} reads route {route} off its detour");
				} else if self.serving() == Some(source) {
					assert_eq!(track.detour, None, "{name:?} reads the serving source on a detour");
				}
			}
		}
		assert_eq!(uses, self.uses, "counted uses differ from the tracks'");
	}

	fn wanted(&mut self, name: track::Key, actions: &mut Vec<Action>) {
		let Some(track) = self.tracks.get_mut(&name) else {
			return;
		};
		track.wanted = true;
		if let TrackState::Parked { .. } = track.state {
			track.state = TrackState::Idle;
		}
		self.redispatch(name, actions);
	}

	fn unwanted(&mut self, name: track::Key, now: Instant, actions: &mut Vec<Action>) {
		let Some(track) = self.tracks.get_mut(&name) else {
			return;
		};
		track.wanted = false;
		// Nothing reads it, so a copy it still drains goes with the park.
		track.draining = None;
		match track.state {
			// A local source is reached again for free: forget the track outright, and a
			// returning reader re-splices the source.
			TrackState::Spliced { source }
				if self
					.serving
					.is_some_and(|(serving, candidate)| serving == source && candidate.local) =>
			{
				track.state = TrackState::Idle;
				actions.push(Action::Forget { track: name });
			}
			// Drop the copy so the source goes idle at once; the track lingers.
			TrackState::Spliced { .. } => {
				track.state = TrackState::Parked { since: now };
				actions.push(Action::Park { track: name });
			}
			TrackState::Parked { .. } => {}
			// A copy still being asked for is dropped with the park, and with it the loss
			// it would have recovered: a returning reader's query is a fresh request.
			TrackState::Idle | TrackState::Querying { .. } => {
				track.state = TrackState::Parked { since: now };
				track.lost = None;
				track.closed = None;
				// An ended track has nothing to drop.
				if track.ended.is_none() {
					actions.push(Action::Park { track: name });
				}
			}
		}
	}

	fn deadline(&mut self, now: Instant, actions: &mut Vec<Action>) {
		// The driver's deadline fired and cleared itself: re-arm whatever is still
		// parked, even if nothing was due yet, or it would never be forgotten.
		// Idle until the driver confirms: a reader that arrived first keeps it.
		self.armed = None;
		while self.parked.first().is_some_and(|(at, _)| *at <= now) {
			let (_, name) = self.parked.pop_first().unwrap();
			let track = self.tracks.get_mut(&name).expect("a parked track is registered");
			track.state = TrackState::Idle;
			actions.push(Action::Forget { track: name });
		}
	}

	fn parked_at(&self, name: &track::Key) -> Option<Instant> {
		match self.tracks.get(name)?.state {
			TrackState::Parked { since } => Some(since.saturating_add(self.linger)),
			_ => None,
		}
	}

	fn next_deadline(&self) -> Option<Instant> {
		self.parked.first().map(|(at, _)| *at)
	}

	fn end(&mut self, err: Error, actions: &mut Vec<Action>) {
		if self.ended {
			return;
		}
		self.ended = true;
		// No Detach: the driver keeps the serving source's copies until End, so a
		// track still waiting on its info can be spliced to the copy it asked.
		self.serving = None;
		actions.push(Action::End { err });
	}
}

/// A front with standbys on, for the standby bench: it serves route 1 with every alternate
/// attached, and each of its read tracks watches one.
#[cfg(all(feature = "async", any(test, feature = "fuzz")))]
pub(crate) struct StandbyBench {
	front: Front,
	next: u64,
}

#[cfg(all(feature = "async", any(test, feature = "fuzz")))]
impl StandbyBench {
	/// `tracks` read tracks, spliced and watching, on a front with `alternates` alternates.
	pub(crate) fn new(tracks: usize, alternates: usize) -> Self {
		let route = |route| Candidate {
			route,
			local: false,
			carried: true,
			claim: false,
		};
		let mut front = Front::new(Duration::from_secs(30)).with_standby(true);
		front.step(Event::Selected {
			best: Some(route(1)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 1,
			result: Ok(1),
		});
		let alternates: Vec<u64> = (2..).take(alternates).collect();
		front.step(Event::Alternates {
			routes: alternates.iter().copied().map(route).collect(),
		});
		for alternate in alternates {
			front.step(Event::AlternateResolved {
				route: alternate,
				result: Ok(alternate),
			});
		}
		let mut bench = Self { front, next: 0 };
		for _ in 0..tracks {
			bench.open();
		}
		bench
	}

	/// Assign, read, and splice one more track, returning its name.
	fn open(&mut self) -> track::Key {
		let name = track::Key::from(format!("track{}", self.next).as_str());
		self.next += 1;
		self.front.step(Event::TrackAssigned {
			track: name.clone(),
			now: Instant::ZERO,
		});
		self.front.step(Event::Wanted { track: name.clone() });
		self.front.step(Event::TrackInfo {
			track: name.clone(),
			source: 1,
			closing: false,
			result: Ok(track::Info::timed()),
			retry: None,
		});
		name
	}

	/// A reader arriving on a new track, which is spliced and watched, then leaving it to be
	/// forgotten: the events one track's reader costs a front of this size.
	pub(crate) fn churn(&mut self) {
		let name = self.open();
		self.front.step(Event::Unwanted {
			track: name.clone(),
			now: Instant::ZERO,
		});
		self.front.step(Event::Forgotten { track: name });
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const LINGER: Duration = Duration::from_secs(30);

	fn remote(route: u64) -> Candidate {
		Candidate {
			route,
			local: false,
			carried: true,
			claim: false,
		}
	}

	fn local(route: u64) -> Candidate {
		Candidate {
			route,
			local: true,
			carried: true,
			claim: false,
		}
	}

	fn info() -> track::Info {
		track::Info::timed()
	}

	fn name(s: &str) -> track::Key {
		track::Key::from(s)
	}

	/// Actions compare by their debug form: `Error` has no equality.
	#[track_caller]
	fn assert_actions(actual: Vec<Action>, expected: &[Action]) {
		assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
	}

	/// The expiry index and next deadline agree with a full scan of the tracks.
	#[track_caller]
	fn assert_index_matches_scan(front: &Front) {
		let scanned: BTreeSet<_> = front
			.tracks
			.iter()
			.filter_map(|(name, track)| match track.state {
				TrackState::Parked { since } => Some((since.saturating_add(front.linger), name.clone())),
				_ => None,
			})
			.collect();
		assert_eq!(front.parked, scanned);
		assert_eq!(front.next_deadline(), scanned.first().map(|(at, _)| *at));
	}

	/// A front querying `source` through `candidate` for the read track `video`.
	fn querying(candidate: Candidate, source: u64) -> Front {
		query_on(Front::new(LINGER), candidate, source)
	}

	/// [`querying`] on `front`.
	fn query_on(mut front: Front, candidate: Candidate, source: u64) -> Front {
		assert_actions(
			front.step(Event::Selected {
				best: Some(candidate),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: candidate.route }],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: candidate.route,
				result: Ok(source),
			}),
			&[Action::Resolve],
		);
		let t0 = Instant::now();
		assert_actions(
			front.step(Event::TrackAssigned {
				track: name("video"),
				now: t0,
			}),
			&[Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			}],
		);
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[
				Action::Query {
					track: name("video"),
					source,
				},
				Action::Arm { at: None },
			],
		);
		front
	}

	/// A front serving `source` through `candidate`, with `video` spliced and read.
	fn serving(candidate: Candidate, source: u64) -> Front {
		serve_on(Front::new(LINGER), candidate, source)
	}

	/// [`serving`] on `front`.
	fn serve_on(front: Front, candidate: Candidate, source: u64) -> Front {
		let mut front = query_on(front, candidate, source);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source,
			}],
		);
		front
	}

	/// A front with standbys on, serving `video` from source 100 on route 1 and watching it
	/// from source 200 on the alternate route 2.
	fn standing_by() -> Front {
		stand_by(serve_on(Front::new(LINGER).with_standby(true), remote(1), 100))
	}

	/// `front`, its `video` watching source 200 on the alternate route 2, which a standby
	/// watches while it is still asked.
	fn stand_by(mut front: Front) -> Front {
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2)],
			}),
			&[
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 2 },
			],
		);
		assert_actions(
			front.step(Event::AlternateResolved {
				route: 2,
				result: Ok(200),
			}),
			&[Action::Watch {
				track: name("video"),
				source: Some(200),
				patience: 0,
			}],
		);
		front
	}

	/// [`standing_by`], with `video` moved to the alternate after its standby found it lagging,
	/// and asking for a standby on the route it left.
	fn moved() -> Front {
		let mut front = standing_by();
		assert_actions(
			front.step(Event::Lagged { track: name("video") }),
			&[
				Action::Unwatch { track: name("video") },
				Action::Query {
					track: name("video"),
					source: 200,
				},
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 1 },
			],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 200,
			}],
		);
		front
	}

	#[test]
	fn standbys_stay_off_by_default() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2)],
			}),
			&[],
		);
	}

	/// A lagging track moves alone to its standby's route, whose standby then watches the route
	/// it left, last among the others: it moves back only once its new route lags that one.
	#[test]
	fn a_moved_track_watches_the_route_it_left_last() {
		let mut front = moved();
		assert_eq!(front.serving(), Some(100), "the front still serves route 1");
		assert_actions(
			front.step(Event::AlternateResolved {
				route: 1,
				result: Ok(101),
			}),
			&[Action::Watch {
				track: name("video"),
				source: Some(101),
				patience: 0,
			}],
		);
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2)],
			}),
			&[],
		);
		// A third route takes the standby ahead of the route the track left.
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2), remote(3)],
			}),
			&[
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 3 },
				Action::Detach {
					source: 101,
					drain: false,
				},
			],
		);
	}

	/// The alternate refusing the track returns it to the copy it left, and that alternate
	/// is not asked for it again.
	#[test]
	fn a_refused_move_returns_to_the_copy_it_left() {
		let mut front = standing_by();
		front.step(Event::Lagged { track: name("video") });
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::NotSupported)),
				retry: None,
			}),
			&[
				Action::Unwatch { track: name("video") },
				Action::Detach {
					source: 200,
					drain: false,
				},
			],
		);
		assert_eq!(front.tracks[&name("video")].state, TrackState::Spliced { source: 100 });
		// Its route stays refused when the table moves, though its source was let go.
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2), remote(3)],
			}),
			&[
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 3 },
			],
		);
	}

	/// The alternate a track moved to closing returns it to the serving source.
	#[test]
	fn a_closed_alternate_returns_its_tracks_to_the_serving_source() {
		let mut front = moved();
		assert_actions(
			front.step(Event::SourceClosed { source: 200 }),
			&[
				Action::Detach {
					source: 200,
					drain: false,
				},
				Action::Query {
					track: name("video"),
					source: 100,
				},
				Action::Unwatch { track: name("video") },
			],
		);
	}

	/// A standby that saw no progress moves to the next alternate, with doubled patience.
	#[test]
	fn a_quiet_standby_moves_to_the_next_alternate() {
		let mut front = standing_by();
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2), remote(3)],
			}),
			&[],
		);
		assert_actions(
			front.step(Event::Quiet { track: name("video") }),
			&[
				Action::Unwatch { track: name("video") },
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 1,
				},
				Action::RequestAlternate { route: 3 },
				Action::Detach {
					source: 200,
					drain: false,
				},
			],
		);
		assert_actions(
			front.step(Event::AlternateResolved {
				route: 3,
				result: Ok(300),
			}),
			&[Action::Watch {
				track: name("video"),
				source: Some(300),
				patience: 1,
			}],
		);
		// Quiet again, with no other alternate standing: a fresh standby on the same route.
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(3)],
			}),
			&[],
		);
		assert_actions(
			front.step(Event::Quiet { track: name("video") }),
			&[
				Action::Unwatch { track: name("video") },
				Action::Watch {
					track: name("video"),
					source: Some(300),
					patience: 2,
				},
			],
		);
	}

	/// A moved track keeps its alternate while nobody reads it, so a returning reader asks the
	/// route it moved to rather than the one that stalled.
	#[test]
	fn a_parked_detour_keeps_its_alternate() {
		let mut front = moved();
		let now = Instant::now();
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now,
			}),
			&[
				Action::Park { track: name("video") },
				Action::Unwatch { track: name("video") },
				Action::Arm {
					at: Some(now.saturating_add(LINGER)),
				},
			],
		);
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[
				Action::Query {
					track: name("video"),
					source: 200,
				},
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 1 },
				Action::Arm { at: None },
			],
		);
	}

	/// A track moving on from one alternate to another keeps the one it leaves until the next
	/// accepts, and returns to it, on its route, when the next refuses.
	#[test]
	fn a_refused_second_move_returns_to_the_alternate_it_left() {
		let mut front = moved();
		assert_actions(
			front.step(Event::Alternates {
				routes: vec![remote(2), remote(3)],
			}),
			&[
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 3 },
			],
		);
		front.step(Event::AlternateResolved {
			route: 3,
			result: Ok(300),
		});
		front.step(Event::Lagged { track: name("video") });
		assert_eq!(front.tracks[&name("video")].state, TrackState::Querying { source: 300 });
		let refused = front.step(Event::TrackInfo {
			track: name("video"),
			source: 300,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotSupported)),
			retry: None,
		});
		assert!(
			!refused
				.iter()
				.any(|action| matches!(action, Action::Detach { source: 200, .. })),
			"{refused:?}"
		);
		let track = &front.tracks[&name("video")];
		assert_eq!(track.state, TrackState::Spliced { source: 200 });
		assert_eq!(track.detour, Some(2));
	}

	/// A move back whose alternate closes before answering leaves the track on the copy it was
	/// reading, on that copy's route.
	#[test]
	fn a_move_back_whose_alternate_closes_stays_on_its_route() {
		let mut front = moved();
		front.step(Event::AlternateResolved {
			route: 1,
			result: Ok(101),
		});
		front.step(Event::Lagged { track: name("video") });
		assert_eq!(front.tracks[&name("video")].state, TrackState::Querying { source: 101 });
		let closed = front.step(Event::SourceClosed { source: 101 });
		assert!(
			!closed
				.iter()
				.any(|action| matches!(action, Action::Detach { source: 200, .. })),
			"{closed:?}"
		);
		let track = &front.tracks[&name("video")];
		assert_eq!(track.state, TrackState::Spliced { source: 200 });
		assert_eq!(track.detour, Some(2));
	}

	/// A content verdict from the alternate a track moved to ends the track, as from any copy.
	#[test]
	fn a_detour_ending_on_a_content_verdict_aborts_the_track() {
		let mut front = moved();
		let actions = front.step(Event::TrackEnded {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotSupported)),
			delivered: true,
		});
		assert!(
			actions.iter().any(|action| matches!(
				action,
				Action::Abort {
					err: Error::Stream(crate::StreamError::NotSupported),
					..
				}
			)),
			"{actions:?}"
		);
	}

	/// A track whose first query goes unanswered while its standby's route reports frames moves
	/// its query there, and the answer to the abandoned query is ignored.
	#[test]
	fn an_unanswered_query_moves_to_the_standby() {
		let mut front = stand_by(query_on(Front::new(LINGER).with_standby(true), remote(1), 100));
		assert_actions(
			front.step(Event::Lagged { track: name("video") }),
			&[
				Action::Unwatch { track: name("video") },
				Action::Query {
					track: name("video"),
					source: 200,
				},
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 0,
				},
				Action::RequestAlternate { route: 1 },
			],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 200,
			}],
		);
	}

	/// A standby whose route never answers reports quiet like any other, and moves to the next.
	#[test]
	fn an_unanswered_alternate_gives_way_to_the_next() {
		let mut front = serve_on(Front::new(LINGER).with_standby(true), remote(1), 100);
		front.step(Event::Alternates {
			routes: vec![remote(2), remote(3)],
		});
		assert_actions(
			front.step(Event::Quiet { track: name("video") }),
			&[
				Action::Unwatch { track: name("video") },
				Action::Watch {
					track: name("video"),
					source: None,
					patience: 1,
				},
				Action::RequestAlternate { route: 3 },
			],
		);
		assert!(!front.asking_alternate(2), "the unanswered request is dropped");
	}

	#[test]
	fn first_source_resolves_and_serves_read_tracks() {
		let front = serving(remote(1), 100);
		assert_eq!(front.serving(), Some(100));
	}

	#[test]
	fn nothing_routable_ends_an_unresolved_front() {
		let mut front = Front::new(LINGER);
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
		assert!(front.ended());
		assert_actions(front.step(Event::Closed), &[]);
	}

	#[test]
	fn unchanged_selection_is_a_no_op() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			}),
			&[],
		);
	}

	#[test]
	fn better_route_takes_over_and_resplices() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[
				Action::Detach {
					source: 100,
					drain: false,
				},
				Action::Query {
					track: name("video"),
					source: 200,
				},
			],
		);
		assert_eq!(front.serving, Some((200, remote(2))));
	}

	#[test]
	fn a_closing_source_answers_while_another_route_is_resolving() {
		let mut front = querying(remote(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: true,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 100,
			}],
		);
	}

	#[test]
	fn a_stale_resolution_is_let_go() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		// The table moved back before the request landed.
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[Action::Detach {
				source: 200,
				drain: false,
			}],
		);
	}

	#[test]
	fn dead_source_reselects_another_route() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::SourceClosed { source: 100 }),
			&[
				Action::Detach {
					source: 100,
					drain: true,
				},
				Action::Reselect,
			],
		);
		assert_eq!(front.excluded_routes(), &HashSet::from([1]));
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(3)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 3 }],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 3,
				result: Ok(300),
			}),
			&[Action::Query {
				track: name("video"),
				source: 300,
			}],
		);
	}

	/// A live source does not keep a front alive once its route is gone: nothing
	/// new may be served from content nobody announces.
	#[test]
	fn retracted_route_with_no_replacement_ends_a_live_front() {
		let mut front = serving(local(1), 100);
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
	}

	#[test]
	fn dead_source_with_no_replacement_ends() {
		let mut front = serving(remote(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
	}

	fn claim(route: u64) -> Candidate {
		Candidate {
			claim: true,
			..remote(route)
		}
	}

	/// A front whose claim's session closed under `video` before its copy failed, with no
	/// other route yet: it waits on the claim the table still shows, never asking it again.
	fn orphaned() -> Front {
		let mut front = serving(claim(1), 100);
		assert_actions(
			front.step(Event::SourceClosed { source: 100 }),
			&[
				Action::Detach {
					source: 100,
					drain: true,
				},
				Action::Reselect,
			],
		);
		assert_eq!(front.excluded_routes(), &HashSet::from([1]));
		assert!(front.waiting());
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Session(crate::SessionError::Cancel)),
				delivered: true,
			}),
			&[],
		);
		front
	}

	/// The claim comes back on another session, a detour learned after the close: the
	/// front resumes on it rather than end.
	#[test]
	fn a_closed_claim_resumes_on_the_session_that_serves_it_next() {
		let mut front = orphaned();
		assert_actions(
			front.step(Event::Selected {
				best: Some(claim(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[Action::Query {
				track: name("video"),
				source: 200,
			}],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 200,
			}],
		);
		assert!(front.lost(&name("video")).is_none());
	}

	/// The session that serves the claim next frames the track differently: its verdict
	/// ends the track, not the closed session's error.
	#[test]
	fn a_closed_claims_next_session_refusing_ends_with_its_verdict() {
		let mut front = orphaned();
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(info().with_compression(track::Compression::Deflate)),
				retry: None,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Stream(crate::StreamError::NotSupported),
				retry: None,
			}],
		);
	}

	/// Nothing serves the claim again: the front ends, and its track with what ended the
	/// copy, the session's error, not the later `Unroutable`.
	#[test]
	fn a_closed_claim_nothing_resumes_ends_with_the_sessions_error() {
		let mut front = orphaned();
		// The claim's debounce ran out: it left the table.
		front.retain_routes(|_| false);
		assert!(!front.waiting());
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
		assert_eq!(
			front.lost(&name("video")).map(|err| err.to_string()),
			Some(Error::Session(crate::SessionError::Cancel).to_string())
		);
	}

	/// The route that serves the claim next refuses the broadcast: every track ends with
	/// that refusal, as its requesters do, not the closed session's error.
	#[test]
	fn a_closed_claims_next_route_refusing_ends_with_its_verdict() {
		let mut front = orphaned();
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			refuse(&mut front, 2),
			&[Action::End {
				err: Error::Stream(crate::StreamError::NotFound),
			}],
		);
		assert!(front.lost(&name("video")).is_none());
	}

	/// The closed source answers a query it was asked before its close, and the copy it
	/// splices then dies while the front waits on its claim: the track waits too, and the
	/// session that serves the claim next resumes it.
	#[test]
	fn a_copy_spliced_after_its_claim_closed_dying_waits_for_the_detour() {
		let mut front = querying(claim(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: true,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 100,
			}],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: true,
				result: Err(Error::Session(crate::SessionError::Cancel)),
				delivered: true,
			}),
			&[],
		);
		assert_eq!(
			front.lost(&name("video")).map(|err| err.to_string()),
			Some(Error::Session(crate::SessionError::Cancel).to_string())
		);
		assert_actions(
			front.step(Event::Selected {
				best: Some(claim(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[Action::Query {
				track: name("video"),
				source: 200,
			}],
		);
	}

	/// A front whose claim closed, asking the route that serves it next, with a copy the
	/// closed source answered after its close spliced in and then dead.
	fn late_copy_died_while_asking() -> Front {
		let mut front = querying(claim(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		assert_actions(
			front.step(Event::Selected {
				best: Some(claim(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: true,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 100,
			}],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: true,
				result: Err(Error::Session(crate::SessionError::Cancel)),
				delivered: true,
			}),
			&[],
		);
		front
	}

	/// The late copy dies while the next route is asked, and that route refuses the
	/// broadcast: the track ends with the refusal, not the closed session's error.
	#[test]
	fn a_late_copy_dying_while_asking_yields_to_a_broadcast_refusal() {
		let mut front = late_copy_died_while_asking();
		assert_actions(
			refuse(&mut front, 2),
			&[Action::End {
				err: Error::Stream(crate::StreamError::NotFound),
			}],
		);
		assert!(front.lost(&name("video")).is_none());
	}

	/// The late copy dies while the next route is asked, whose source then refuses the
	/// track: the track aborts with that refusal, not the closed session's error.
	#[test]
	fn a_late_copy_dying_while_asking_yields_to_a_track_refusal() {
		let mut front = late_copy_died_while_asking();
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[Action::Query {
				track: name("video"),
				source: 200,
			}],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::NotSupported)),
				retry: None,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Stream(crate::StreamError::NotSupported),
				retry: None,
			}],
		);
	}

	fn refuse(front: &mut Front, route: u64) -> Vec<Action> {
		front.step(Event::Resolved {
			route,
			result: Err(Refusal {
				err: Error::Stream(crate::StreamError::NotFound),
				standing: true,
			}),
		})
	}

	/// The winning route's refusal is the answer: no other route is asked.
	#[test]
	fn standing_refusal_ends_the_front() {
		let mut front = Front::new(LINGER);
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			refuse(&mut front, 1),
			&[Action::End {
				err: Error::Stream(crate::StreamError::NotFound),
			}],
		);
		assert!(front.ended());
	}

	/// The serving source died and its replacement refuses the path: the front ends with
	/// that refusal rather than trying a third route.
	#[test]
	fn standing_refusal_after_the_source_died_ends_the_front() {
		let mut front = serving(remote(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			refuse(&mut front, 2),
			&[Action::End {
				err: Error::Stream(crate::StreamError::NotFound),
			}],
		);
	}

	/// A better route refusing ends the front even while another source serves: its read
	/// tracks finish on the copies they are spliced from, and a new request gets the refusal.
	#[test]
	fn standing_refusal_while_serving_ends_the_front() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			refuse(&mut front, 2),
			&[Action::End {
				err: Error::Stream(crate::StreamError::NotFound),
			}],
		);
		assert!(front.excluded_routes().is_empty());
	}

	#[test]
	fn retracted_route_is_not_a_refusal() {
		let mut front = Front::new(LINGER);
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::Resolved {
				route: 1,
				result: Err(Refusal {
					err: Error::Stream(crate::StreamError::Unroutable),
					standing: false,
				}),
			}),
			&[Action::Reselect],
		);
		assert!(front.excluded_routes().is_empty());
		assert!(!front.ended());
	}

	#[test]
	fn a_source_refusing_a_track_aborts_it_and_nothing_else() {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackAssigned {
			track: name("audio"),
			now: Instant::now(),
		});
		front.step(Event::Wanted { track: name("audio") });
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("audio"),
				source: 100,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::NotFound)),
				retry: None,
			}),
			&[Action::Abort {
				track: name("audio"),
				err: Error::Stream(crate::StreamError::NotFound),
				retry: None,
			}],
		);
		assert_eq!(front.tracks[&name("video")].state, TrackState::Spliced { source: 100 });
	}

	#[test]
	fn a_closing_source_refusal_is_not_a_verdict() {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackAssigned {
			track: name("audio"),
			now: Instant::now(),
		});
		front.step(Event::Wanted { track: name("audio") });
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("audio"),
				source: 100,
				closing: true,
				result: Err(Error::Stream(crate::StreamError::NotFound)),
				retry: None,
			}),
			&[],
		);
		assert!(front.tracks[&name("audio")].refused.is_empty());
		// The replacement is asked afresh.
		front.step(Event::SourceClosed { source: 100 });
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		let actions = front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		assert!(
			actions
				.iter()
				.any(|action| matches!(action, Action::Query { track, source: 200 } if *track.name == *"audio"))
		);
	}

	#[test]
	fn a_copy_dying_after_delivering_resplices() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Dropped),
				delivered: true,
			}),
			&[Action::Query {
				track: name("video"),
				source: 100,
			}],
		);
	}

	/// A copy reset before delivering, seen only once its source began closing, is no
	/// refusal, yet ends the track with the reset rather than `Unroutable` when nothing
	/// replaces the source, or when its replacement refuses. The driver reports it as the copy's end once spliced, or as the answer to
	/// its query when the reset came before the metadata was read.
	#[test]
	fn a_closing_source_reset_reports_the_loss() {
		let reset = || Error::from(crate::StreamError::Session(crate::SessionError::Cancel));
		let ended = || {
			let mut front = serving(local(1), 100);
			let actions = front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: true,
				result: Err(reset()),
				delivered: false,
			});
			(front, actions)
		};
		let answered = || {
			let mut front = querying(local(1), 100);
			let actions = front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: true,
				result: Err(reset()),
				retry: None,
			});
			(front, actions)
		};
		for (mut front, actions) in [ended(), answered()] {
			assert_actions(actions, &[]);
			assert!(front.tracks[&name("video")].refused.is_empty());
			front.step(Event::SourceClosed { source: 100 });

			let mut replaced = front.clone();
			replaced.step(Event::Selected {
				best: Some(local(2)),
				serving_closing: false,
				superseded: false,
			});
			replaced.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			});
			assert_actions(
				replaced.step(Event::TrackInfo {
					track: name("video"),
					source: 200,
					closing: false,
					result: Err(Error::Stream(crate::StreamError::NotFound)),
					retry: None,
				}),
				&[Action::Abort {
					track: name("video"),
					err: reset(),
					retry: None,
				}],
			);

			assert_actions(
				front.step(Event::Selected {
					best: None,
					serving_closing: false,
					superseded: false,
				}),
				&[Action::End {
					err: Error::Stream(crate::StreamError::Unroutable),
				}],
			);
			assert_eq!(
				front.lost(&name("video")).map(|err| err.to_string()),
				Some(reset().to_string())
			);
		}
	}

	/// A source that loses a copy mid-serve and then refuses its re-splice, such as a
	/// closing publisher, ends the track with the loss, not the refusal.
	#[test]
	fn a_refused_resplice_reports_the_loss() {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: true,
		});
		assert!(matches!(front.lost(&name("video")), Some(Error::Dropped)));
		// A reader leaving abandons the recovery, so its loss is not reported later.
		let mut parked = front.clone();
		parked.step(Event::Unwanted {
			track: name("video"),
			now: Instant::now(),
		});
		assert!(parked.lost(&name("video")).is_none());
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::NotFound)),
				retry: None,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Dropped,
				retry: None,
			}],
		);
	}

	#[test]
	fn a_copy_verdict_aborts_without_querying_again() {
		for candidate in [remote(1), local(1)] {
			for err in [
				Error::from(crate::StreamError::FrameTooLarge),
				Error::from(crate::StreamError::MalformedTrack),
				Error::Stream(crate::StreamError::App(7)),
				Error::Stream(crate::StreamError::NotFound),
				Error::Stream(crate::StreamError::NotSupported),
			] {
				let mut front = serving(candidate, 100);
				assert_actions(
					front.step(Event::TrackEnded {
						track: name("video"),
						source: 100,
						closing: false,
						result: Err(err.clone()),
						delivered: true,
					}),
					&[Action::Abort {
						track: name("video"),
						err,
						retry: None,
					}],
				);
				assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
			}
		}
	}

	/// A route losing the content judges the route, not the track: whether its copy fails
	/// unroutable after delivering or it refuses the track so, the track waits for another
	/// source rather than end, and asks the same one again only once the table moves.
	#[test]
	fn an_unroutable_route_strands_the_track_until_the_table_moves() {
		for err in [
			Error::Stream(crate::StreamError::Unroutable),
			Error::from(crate::StreamError::Unroutable),
		] {
			let mut front = serving(remote(1), 100);
			let lost = Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(err.clone()),
				delivered: true,
			};
			assert_actions(front.step(lost), &[]);
			// The table moved while the same route still wins: ask it again.
			let query = [Action::Query {
				track: name("video"),
				source: 100,
			}];
			let same = Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			};
			assert_actions(front.step(same.clone()), &query);
			// Refused the same way: still waiting, and a reader returning asks nothing.
			let refused = Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(err.clone()),
				retry: None,
			};
			assert_actions(front.step(refused), &[]);
			assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
			// Another route serves it.
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			});
			assert_actions(
				front.step(Event::Resolved {
					route: 2,
					result: Ok(200),
				}),
				&[
					Action::Detach {
						source: 100,
						drain: false,
					},
					Action::Query {
						track: name("video"),
						source: 200,
					},
				],
			);
			assert!(!front.ended());
			// With no route left the front ends, and the track with the route's loss.
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(err.clone()),
				retry: None,
			});
			assert_actions(
				front.step(Event::Selected {
					best: None,
					serving_closing: false,
					superseded: false,
				}),
				&[Action::End {
					err: Error::Stream(crate::StreamError::Unroutable),
				}],
			);
			assert_eq!(
				front.lost(&name("video")).map(|err| err.to_string()),
				Some(err.to_string())
			);

			// A minted identity has no other route, and a local publisher's word is the track's
			// verdict with no news in flight to overtake it: either refusal ends the track, as
			// does a local copy failing so.
			for (local, carried) in [(false, false), (true, true)] {
				let candidate = Candidate {
					route: 1,
					local,
					carried,
					claim: false,
				};
				let abort = [Action::Abort {
					track: name("video"),
					err: err.clone(),
					retry: None,
				}];
				let mut front = querying(candidate, 100);
				let refused = Event::TrackInfo {
					track: name("video"),
					source: 100,
					closing: false,
					result: Err(err.clone()),
					retry: None,
				};
				assert_actions(front.step(refused), &abort);
				if local {
					let mut front = serving(candidate, 100);
					let lost = Event::TrackEnded {
						track: name("video"),
						source: 100,
						closing: false,
						result: Err(err.clone()),
						delivered: true,
					};
					assert_actions(front.step(lost), &abort);
				}
			}
		}
	}

	/// A claim whose identity another one now wins the path from refuses nothing it could later
	/// answer: a track it refused unroutable ends with the refusal, whether the loss of the path
	/// is learned after the refusal or before it, rather than ask the claim again. A track it
	/// delivered, then lost, still waits for the table, and so does any other route's refusal,
	/// since another route of the identity may continue it.
	#[test]
	fn a_superseded_claims_refusal_ends_the_track() {
		let selected = |best, superseded| Event::Selected {
			best: Some(best),
			serving_closing: false,
			superseded,
		};
		let refused = || Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::from(crate::StreamError::Unroutable)),
			retry: None,
		};
		let abort = [Action::Abort {
			track: name("video"),
			err: Error::from(crate::StreamError::Unroutable),
			retry: None,
		}];

		// Refused while it still wins, then the table moves to another identity's win.
		let mut front = querying(claim(1), 100);
		assert_actions(front.step(refused()), &[]);
		assert_actions(front.step(selected(claim(1), true)), &abort);
		assert!(!front.ended(), "the front keeps serving its other tracks");
		assert_actions(front.step(selected(claim(1), true)), &[]);

		// Refused after the loss was learned.
		let mut front = querying(claim(1), 100);
		front.step(selected(claim(1), true));
		assert_actions(front.step(refused()), &abort);

		// The identity winning again leaves a refusal to wait for the table, as before.
		let mut front = querying(claim(1), 100);
		front.step(selected(claim(1), true));
		front.step(selected(claim(1), false));
		assert_actions(front.step(refused()), &[]);

		// A route that is no claim leaves it to another route of the identity, the loss learned
		// either way round.
		let mut front = querying(remote(1), 100);
		assert_actions(front.step(refused()), &[]);
		assert_actions(
			front.step(selected(remote(1), true)),
			&[Action::Query {
				track: name("video"),
				source: 100,
			}],
		);
		let mut front = querying(remote(1), 100);
		front.step(selected(remote(1), true));
		assert_actions(front.step(refused()), &[]);

		// A copy that delivered and lost its claim waits for another route of the identity,
		// and a refusal after the loss was learned does not end it either.
		let mut front = serving(claim(1), 100);
		front.step(selected(claim(1), true));
		let lost = || Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::Unroutable)),
			delivered: true,
		};
		assert_actions(front.step(lost()), &[]);
		assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
		front.step(selected(claim(2), true));
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[
				Action::Detach {
					source: 100,
					drain: false,
				},
				Action::Query {
					track: name("video"),
					source: 200,
				},
			],
		);
		// The replacement's refusal leaves it eligible for another route of the identity.
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::Unroutable)),
				retry: None,
			}),
			&[],
		);

		// A finished track's refused reroute concludes it, rather than ask again.
		let mut front = serving(claim(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		});
		front.step(selected(claim(1), true));
		let refused = || Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::from(crate::StreamError::Unroutable)),
			retry: None,
		};
		assert_actions(front.step(refused()), &[Action::Conclude { track: name("video") }]);

		// Unless a replacement is already on its way, which reroutes it once it attaches.
		let mut front = serving(claim(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		});
		front.step(selected(claim(2), true));
		assert_actions(front.step(refused()), &[]);
	}

	/// A track still read from a draining copy reads on after the loss of the path, and ends
	/// with that copy's verdict rather than wait for an answer that will not come.
	#[test]
	fn a_superseded_identity_lets_a_draining_copy_run_out() {
		let mut front = serving(claim(1), 100);
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::from(crate::StreamError::Unroutable)),
			retry: None,
		});
		assert_actions(
			front.step(Event::Selected {
				best: Some(claim(2)),
				serving_closing: false,
				superseded: true,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::App(7))),
				delivered: true,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Stream(crate::StreamError::App(7)),
				retry: None,
			}],
		);
	}

	/// The table moving toward a route that has yet to answer is no news for a stranded track:
	/// it waits for that answer, or asks its own route again once that route wins back.
	#[test]
	fn a_pending_takeover_leaves_a_stranded_track_waiting() {
		let stranded = || {
			let mut front = serving(remote(1), 100);
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::Unroutable)),
				delivered: true,
			});
			// A cheaper route wins: ask it, and nothing else.
			let cheaper = Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			};
			assert_actions(front.step(cheaper.clone()), &[Action::Request { route: 2 }]);
			assert_actions(front.step(cheaper), &[]);
			front
		};

		// It answers: the track asks it.
		let mut front = stranded();
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[
				Action::Detach {
					source: 100,
					drain: false,
				},
				Action::Query {
					track: name("video"),
					source: 200,
				},
			],
		);

		// It leaves first: the serving route wins again, which is the news the track waited for.
		let mut front = stranded();
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Query {
				track: name("video"),
				source: 100,
			}],
		);
	}

	/// The serving source refuses a track unroutable while the copy it replaces still drains.
	/// Once the table moves, the source is asked again with the draining copy still read, and
	/// its answer replaces it. A request for the track after it aborted starts unstranded.
	#[test]
	fn a_stranded_track_still_draining_asks_again_when_the_table_moves() {
		let replaced = || {
			let mut front = serving(remote(1), 100);
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			});
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			});
			let refused = Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(Error::from(crate::StreamError::Unroutable)),
				retry: None,
			};
			assert_actions(front.step(refused), &[]);
			front
		};
		let query = [Action::Query {
			track: name("video"),
			source: 200,
		}];

		let mut front = replaced();
		let moved = Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		};
		assert_actions(front.step(moved), &query);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 200,
			}],
		);

		// The draining copy fails for good; a fresh request asks the serving source.
		let mut front = replaced();
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::App(7))),
				delivered: true,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Stream(crate::StreamError::App(7)),
				retry: None,
			}],
		);
		front.step(Event::TrackAssigned {
			track: name("video"),
			now: Instant::now(),
		});
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[query[0].clone(), Action::Arm { at: None }],
		);
	}

	/// A replaced copy that delivered nothing loses its route after its replacement refused
	/// the track: the replacement's answer stands, so the track ends with it rather than wait
	/// on a route nothing serves from.
	#[test]
	fn a_drained_copy_lost_as_unroutable_leaves_the_serving_refusal_standing() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		let refused = Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound)),
			retry: None,
		};
		assert_actions(front.step(refused), &[]);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::from(crate::StreamError::Unroutable)),
				delivered: false,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Stream(crate::StreamError::NotFound),
				retry: None,
			}],
		);
	}

	/// A replaced copy still draining fails unroutable after its replacement refused the
	/// track so: the track waits on the serving source, the one it asks once the table moves.
	#[test]
	fn a_drained_copy_lost_as_unroutable_waits_on_the_serving_source() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		let unroutable = || Error::from(crate::StreamError::Unroutable);
		let refused = Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(unroutable()),
			retry: None,
		};
		assert_actions(front.step(refused), &[]);
		let drained = Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(unroutable()),
			delivered: true,
		};
		assert_actions(front.step(drained), &[]);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Query {
				track: name("video"),
				source: 200,
			}],
		);
	}

	/// Under a minted identity a re-request could reach another stream, so the track ends
	/// with the error instead, whether the route is a peer's or a local broadcast.
	#[test]
	fn a_copy_dying_under_a_minted_identity_ends_the_track() {
		for (local, closing) in [(false, false), (false, true), (true, false)] {
			let mut front = serving(
				Candidate {
					route: 1,
					local,
					carried: false,
					claim: false,
				},
				100,
			);
			assert_actions(
				front.step(Event::TrackEnded {
					track: name("video"),
					source: 100,
					closing,
					result: Err(Error::Stream(crate::StreamError::App(7))),
					delivered: true,
				}),
				&[Action::Abort {
					track: name("video"),
					err: Error::Stream(crate::StreamError::App(7)),
					retry: None,
				}],
			);
			// A returning reader is not re-spliced either.
			assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
		}
	}

	/// A copy that fails while a switch to another route is under way waits for it,
	/// whatever its error: the route the switch leaves may be what failed, so the new
	/// source continues the track rather than the old one refusing it.
	#[test]
	fn a_copy_failing_during_a_switch_waits_for_it() {
		for err in [
			Error::Stream(crate::StreamError::Unroutable),
			Error::from(crate::StreamError::Unroutable),
			Error::Dropped,
		] {
			let mut front = serving(remote(1), 100);
			assert_actions(
				front.step(Event::Selected {
					best: Some(remote(2)),
					serving_closing: false,
					superseded: false,
				}),
				&[Action::Request { route: 2 }],
			);
			assert_actions(
				front.step(Event::TrackEnded {
					track: name("video"),
					source: 100,
					closing: false,
					result: Err(err.clone()),
					delivered: true,
				}),
				&[],
			);
			let actions = front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			});
			assert!(
				actions
					.iter()
					.any(|action| matches!(action, Action::Query { track, source: 200 } if *track.name == *"video")),
				"{err}: {actions:?}"
			);
			assert!(
				!actions.iter().any(|action| matches!(action, Action::Abort { .. })),
				"{err}: {actions:?}"
			);
		}
	}

	/// A track still asking a source when it closes is spliced to that source's copy once
	/// its info arrives, while the switch away is under way. When that copy fails, no
	/// source serves to judge the identity by, so the route the switch asks does: the
	/// track waits for it rather than ending.
	#[test]
	fn a_copy_of_a_closed_source_failing_during_a_switch_waits_for_it() {
		let mut front = querying(remote(1), 100);
		assert_actions(
			front.step(Event::SourceClosed { source: 100 }),
			&[
				Action::Detach {
					source: 100,
					drain: true,
				},
				Action::Reselect,
			],
		);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(3)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 3 }],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: true,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 100,
			}],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: true,
				result: Err(Error::Stream(crate::StreamError::Unroutable)),
				delivered: true,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 3,
				result: Ok(300),
			}),
			&[Action::Query {
				track: name("video"),
				source: 300,
			}],
		);
	}

	/// A switch given up on, with the serving route the best again, leaves a track that
	/// waited on it to the serving source, which a lost copy re-asks.
	#[test]
	fn a_switch_given_up_on_asks_the_serving_source_again() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: true,
		});
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Query {
				track: name("video"),
				source: 100,
			}],
		);
	}

	/// A switch the target retracted ends with a refusal that is not standing: the serving
	/// route winning the reselect still asks the track that waited on it.
	#[test]
	fn a_switch_refused_without_standing_asks_the_serving_source_again() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Dropped),
				delivered: true,
			}),
			&[],
		);
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Err(Refusal {
					err: Error::Stream(crate::StreamError::NotFound),
					standing: false,
				}),
			}),
			&[Action::Reselect],
		);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Query {
				track: name("video"),
				source: 100,
			}],
		);
	}

	#[test]
	fn a_copy_dying_before_delivering_is_a_refusal() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Dropped),
				delivered: false,
			}),
			&[Action::Abort {
				track: name("video"),
				err: Error::Dropped,
				retry: None,
			}],
		);
	}

	#[test]
	fn a_completed_copy_finishes_the_track() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Ok(()),
				delivered: true,
			}),
			&[Action::Finish { track: name("video") }],
		);
	}

	#[test]
	fn incompatible_copy_is_refused() {
		// A copy of the same identity claims identical content, so every field counts, `refresh` too.
		let differing = [
			track::Info {
				max_age: Some(Duration::from_secs(1)),
				..info()
			},
			track::Info {
				compression: crate::track::Compression::Deflate,
				..info()
			},
			track::Info {
				refresh: crate::track::Refresh::default().with_ratio(4),
				..info()
			},
		];
		for other in differing {
			let mut front = serving(remote(1), 100);
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			});
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			});
			// The source it replaced keeps feeding the track (the audit's F3)...
			assert_actions(
				front.step(Event::TrackInfo {
					track: name("video"),
					source: 200,
					closing: false,
					result: Ok(other),
					retry: None,
				}),
				&[],
			);
			// ...and the refusal stands once that runs out.
			assert_actions(
				front.step(Event::TrackEnded {
					track: name("video"),
					source: 100,
					closing: false,
					result: Err(Error::Dropped),
					delivered: true,
				}),
				&[Action::Abort {
					track: name("video"),
					err: Error::Stream(crate::StreamError::NotSupported),
					retry: None,
				}],
			);
		}
	}

	#[test]
	fn unread_track_parks_then_is_forgotten_after_the_linger() {
		let mut front = serving(remote(1), 100);
		let t0 = Instant::now();
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now: t0,
			}),
			&[
				Action::Park { track: name("video") },
				Action::Arm {
					at: Some(t0.saturating_add(LINGER)),
				},
			],
		);
		// Too early: nothing released, but the deadline is armed again since the
		// driver clears it on firing.
		assert_actions(
			front.step(Event::Deadline {
				now: t0.saturating_add(LINGER / 2),
			}),
			&[Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			}],
		);
		// The driver cleared the fired deadline itself; nothing is parked, so
		// nothing re-arms.
		assert_actions(
			front.step(Event::Deadline {
				now: t0.saturating_add(LINGER),
			}),
			&[Action::Forget { track: name("video") }],
		);
		assert!(front.info.contains_key(&name("video")));
		assert_actions(front.step(Event::Forgotten { track: name("video") }), &[]);
		assert!(!front.tracks.contains_key(&name("video")));
		// Its metadata goes with it, so endless track names grow nothing.
		assert!(!front.info.contains_key(&name("video")));
	}

	/// A reader that looked the track up before the driver could forget it keeps
	/// it: the driver feeds `Wanted` instead of `Forgotten`, and the track re-splices.
	#[test]
	fn a_reader_racing_the_forget_keeps_the_track() {
		let mut front = serving(remote(1), 100);
		let t0 = Instant::now();
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		});
		assert_actions(
			front.step(Event::Deadline {
				now: t0.saturating_add(LINGER),
			}),
			&[Action::Forget { track: name("video") }],
		);
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[Action::Query {
				track: name("video"),
				source: 100,
			}],
		);
	}

	/// A front nobody holds stays while its track lingers, so a returning reader still
	/// finds the cache, and retires once the track is forgotten.
	#[test]
	fn an_unread_front_retires_after_the_linger() {
		let mut front = serving(remote(1), 100);
		let t0 = Instant::now();
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		});
		assert_actions(front.step(Event::Unheld), &[]);
		assert_actions(
			front.step(Event::Deadline {
				now: t0.saturating_add(LINGER),
			}),
			&[Action::Forget { track: name("video") }],
		);
		assert_actions(front.step(Event::Forgotten { track: name("video") }), &[Action::Retire]);
		assert_actions(
			front.step(Event::Retired),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Cancel),
			}],
		);
		assert!(front.ended());
	}

	/// A consumer holding the broadcast keeps a front with no track, since it may still
	/// ask for one. A local source's unread track goes at once, so its front retires as
	/// soon as the holder leaves.
	#[test]
	fn a_held_front_stays_without_tracks() {
		let mut front = serving(local(1), 100);
		front.step(Event::Unwanted {
			track: name("video"),
			now: Instant::now(),
		});
		assert_actions(front.step(Event::Forgotten { track: name("video") }), &[]);
		assert_actions(front.step(Event::Unheld), &[Action::Retire]);
	}

	/// A front nobody holds stays while it waits to learn a route, and retires once it asks
	/// one, rather than waiting on an answer nobody will read.
	#[test]
	fn an_unheld_front_retires_once_it_asks() {
		let mut front = serving(local(1), 100);
		front.step(Event::Unwanted {
			track: name("video"),
			now: Instant::now(),
		});
		front.step(Event::Forgotten { track: name("video") });
		assert_actions(
			front.step(Event::SourceClosed { source: 100 }),
			&[
				Action::Detach {
					source: 100,
					drain: true,
				},
				Action::Reselect,
			],
		);
		assert_actions(front.step(Event::Unheld), &[]);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }, Action::Retire],
		);

		// Still resolving its first route.
		let mut front = Front::new(LINGER);
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(front.step(Event::Unheld), &[Action::Retire]);
	}

	/// A request that joined before the driver could retire the front keeps it: the
	/// driver feeds `Held` instead of `Retired`, and the front retires only once that
	/// holder leaves too.
	#[test]
	fn a_request_racing_the_retire_keeps_the_front() {
		let mut front = serving(local(1), 100);
		front.step(Event::Unwanted {
			track: name("video"),
			now: Instant::now(),
		});
		front.step(Event::Forgotten { track: name("video") });
		assert_actions(front.step(Event::Unheld), &[Action::Retire]);
		assert_actions(front.step(Event::Held), &[]);
		assert!(!front.ended());
		assert_actions(front.step(Event::Unheld), &[Action::Retire]);
		assert_actions(
			front.step(Event::Retired),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Cancel),
			}],
		);
	}

	/// A finished track stays for readers still draining it and for the linger
	/// after the last one, and is then forgotten. A replacement source reroutes it for the
	/// reads still holding it, without touching the linger.
	#[test]
	fn a_finished_track_lingers_then_is_forgotten() {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Ok(()),
				delivered: true,
			}),
			&[Action::Finish { track: name("video") }],
		);
		let t0 = Instant::now();
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now: t0,
			}),
			&[Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			}],
		);
		// A returning reader reads what it holds: no query, and the linger waits.
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[Action::Arm { at: None }],
		);
		// A replacement source asks for its copy, and splices the answer, for a group still
		// read on the track. Nothing ends or lingers again.
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[
				Action::Detach {
					source: 100,
					drain: false,
				},
				Action::Reroute {
					track: name("video"),
					source: 200,
				},
			],
		);
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(info()),
				retry: None,
			}),
			&[Action::Splice {
				track: name("video"),
				source: 200,
			}],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(()),
				delivered: false,
			}),
			&[],
		);
		let t1 = t0.saturating_add(LINGER);
		front.step(Event::Unwanted {
			track: name("video"),
			now: t1,
		});
		assert_actions(
			front.step(Event::Deadline {
				now: t1.saturating_add(LINGER),
			}),
			&[Action::Forget { track: name("video") }],
		);
		front.step(Event::Forgotten { track: name("video") });
		assert!(!front.tracks.contains_key(&name("video")));
	}

	/// A rerouted copy of a finished track joins its reads only from the serving source and
	/// with the track's metadata. A lost route is asked again once the table moves. That
	/// source refusing it, other than closing or losing the route, concludes the track:
	/// nothing is rerouted again. A parked one keeps its linger either way.
	#[test]
	fn a_finished_track_splices_only_a_matching_copy_from_the_serving_source() {
		for refusal in [
			None,
			Some(Ok(track::Info::default())),
			Some(Err(Error::Stream(crate::StreamError::NotFound))),
		] {
			let mut front = serving(remote(1), 100);
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Ok(()),
				delivered: true,
			});
			let t0 = Instant::now();
			front.step(Event::Unwanted {
				track: name("video"),
				now: t0,
			});
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			});
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			});
			let answer = |source, closing, result| Event::TrackInfo {
				track: name("video"),
				source,
				closing,
				result,
				retry: None,
			};

			// From a source the front no longer serves from, a closing one's refusal, or a
			// lost route's.
			assert_actions(front.step(answer(100, false, Ok(info()))), &[]);
			assert_actions(
				front.step(answer(200, true, Err(Error::Stream(crate::StreamError::NotFound)))),
				&[],
			);
			assert_actions(
				front.step(answer(200, false, Err(Error::Stream(crate::StreamError::Unroutable)))),
				&[],
			);
			// The lost route is asked again once the table moves, and only then.
			let moved = || Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			};
			assert_actions(
				front.step(moved()),
				&[Action::Reroute {
					track: name("video"),
					source: 200,
				}],
			);
			assert_actions(front.step(moved()), &[]);
			match refusal {
				// Other metadata, or a refusal.
				Some(result) => {
					assert_actions(
						front.step(answer(200, false, result)),
						&[Action::Conclude { track: name("video") }],
					);
					assert_actions(front.step(answer(200, false, Ok(info()))), &[]);
					front.step(Event::Selected {
						best: Some(remote(1)),
						serving_closing: false,
						superseded: false,
					});
					assert_actions(
						front.step(Event::Resolved {
							route: 1,
							result: Ok(300),
						}),
						&[Action::Detach {
							source: 200,
							drain: false,
						}],
					);
				}
				None => assert_actions(
					front.step(answer(200, false, Ok(info()))),
					&[Action::Splice {
						track: name("video"),
						source: 200,
					}],
				),
			}
			assert_index_matches_scan(&front);
			assert_eq!(front.next_deadline(), Some(t0.saturating_add(LINGER)));
		}
	}

	/// A local route has no stale view to wait out: its unroutable answer for a finished
	/// track's rerouted copy concludes the track, as any other refusal does.
	#[test]
	fn a_local_routes_unroutable_answer_concludes_a_finished_track() {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		});
		front.step(Event::Selected {
			best: Some(local(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::Unroutable)),
				retry: None,
			}),
			&[Action::Conclude { track: name("video") }],
		);
	}

	/// An aborted track lingers the same way rather than staying for the life of
	/// the front.
	#[test]
	fn an_aborted_track_lingers_then_is_forgotten() {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: false,
		});
		let t0 = Instant::now();
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now: t0,
			}),
			&[Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			}],
		);
		assert_actions(
			front.step(Event::Deadline {
				now: t0.saturating_add(LINGER),
			}),
			&[Action::Forget { track: name("video") }],
		);
		front.step(Event::Forgotten { track: name("video") });
		assert!(!front.tracks.contains_key(&name("video")));
	}

	/// A local source keeps its own cache, so an unread track is forgotten at once.
	#[test]
	fn an_unread_local_track_is_forgotten_at_once() {
		let mut front = serving(local(1), 100);
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now: Instant::now(),
			}),
			&[Action::Forget { track: name("video") }],
		);
	}

	#[test]
	fn a_returning_reader_cancels_the_linger() {
		let mut front = serving(remote(1), 100);
		let t0 = Instant::now();
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		});
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[
				Action::Query {
					track: name("video"),
					source: 100,
				},
				Action::Arm { at: None },
			],
		);
	}

	#[test]
	fn returning_reader_preserves_other_tracks_deadlines() {
		let mut front = serving(remote(1), 100);
		let now = Instant::now();
		front.step(Event::Unwanted {
			track: name("video"),
			now,
		});
		front.step(Event::TrackAssigned {
			track: name("audio"),
			now: now.saturating_add(LINGER / 2),
		});
		assert_actions(
			front.step(Event::Wanted { track: name("video") }),
			&[
				Action::Query {
					track: name("video"),
					source: 100,
				},
				Action::Arm {
					at: Some(now.saturating_add(LINGER).saturating_add(LINGER / 2)),
				},
			],
		);
		assert_actions(
			front.step(Event::Deadline {
				now: now.saturating_add(LINGER).saturating_add(LINGER / 2),
			}),
			&[Action::Forget { track: name("audio") }],
		);
		assert_actions(front.step(Event::Forgotten { track: name("audio") }), &[]);
		assert!(front.tracks.contains_key(&name("video")));
	}

	/// A track whose reader left before the front saw it is never spliced, and is
	/// forgotten after the linger rather than kept as a stub.
	#[test]
	fn unread_track_is_never_spliced() {
		let mut front = serving(remote(1), 100);
		let t0 = Instant::now();
		front.step(Event::TrackAssigned {
			track: name("audio"),
			now: t0,
		});
		assert_eq!(front.tracks[&name("audio")].state, TrackState::Parked { since: t0 });
		assert_actions(
			front.step(Event::Deadline {
				now: t0.saturating_add(LINGER),
			}),
			&[Action::Forget { track: name("audio") }],
		);
	}

	/// A newer publisher at the path takes over, local or not, and closing or not: the
	/// path is the same broadcast.
	#[test]
	fn a_newcomer_takes_over_the_incumbent() {
		for closing in [false, true] {
			let mut front = serving(local(1), 100);
			assert_actions(
				front.step(Event::Selected {
					best: Some(remote(2)),
					serving_closing: closing,
					superseded: false,
				}),
				&[Action::Request { route: 2 }],
			);
		}
	}

	/// The serving source ending resumes through whatever else serves the path.
	#[test]
	fn the_incumbent_ending_resumes_elsewhere() {
		let mut front = serving(local(1), 100);
		assert_actions(
			front.step(Event::SourceClosed { source: 100 }),
			&[
				Action::Detach {
					source: 100,
					drain: true,
				},
				Action::Reselect,
			],
		);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
	}

	#[test]
	fn teardown_ends_everything() {
		let mut front = serving(remote(1), 100);
		assert_actions(front.step(Event::Closed), &[Action::End { err: Error::Closed }]);
	}

	#[test]
	fn deadline_index_matches_scan_across_track_transitions() {
		use rand::{RngExt, SeedableRng};

		let mut rng = rand::rngs::StdRng::seed_from_u64(0x66726f6e74);
		let mut front = serving(remote(1), 100);
		let mut now = Instant::now();
		for _ in 0..4096 {
			let track = name(&format!("track-{}", rng.random_range(0..32)));
			let event = if !front.tracks.contains_key(&track) {
				Event::TrackAssigned { track, now }
			} else {
				match rng.random_range(0..4) {
					0 => Event::Wanted { track },
					1 => Event::Unwanted { track, now },
					2 => {
						now = now.saturating_add(LINGER / 4);
						Event::Deadline { now }
					}
					_ => Event::TrackInfo {
						track,
						source: 100,
						closing: false,
						result: Ok(info()),
						retry: None,
					},
				}
			};
			for action in front.step(event) {
				if let Action::Forget { track } = action {
					front.step(Event::Forgotten { track });
				}
			}
			assert_index_matches_scan(&front);
		}
	}

	/// Every key of events up to a small depth, over a small alphabet,
	/// checked against the invariants the driver relies on.
	#[test]
	fn bounded_keys_hold_the_invariants() {
		let t0 = Instant::now();
		let alphabet: Vec<Event> = vec![
			Event::Selected {
				best: Some(remote(1)),
				serving_closing: false,
				superseded: false,
			},
			// A claim, which its source closing leaves excluded but waited on.
			Event::Selected {
				best: Some(claim(2)),
				serving_closing: false,
				superseded: false,
			},
			Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			},
			Event::Resolved {
				route: 1,
				result: Ok(100),
			},
			Event::Resolved {
				route: 2,
				result: Ok(200),
			},
			Event::Resolved {
				route: 2,
				result: Err(Refusal {
					err: Error::Stream(crate::StreamError::NotFound),
					standing: true,
				}),
			},
			Event::SourceClosed { source: 100 },
			Event::SourceClosed { source: 200 },
			Event::TrackAssigned {
				track: name("v"),
				now: t0,
			},
			Event::Wanted { track: name("v") },
			Event::Unwanted {
				track: name("v"),
				now: t0,
			},
			Event::TrackInfo {
				track: name("v"),
				source: 100,
				closing: false,
				result: Ok(info()),
				retry: None,
			},
			Event::TrackInfo {
				track: name("v"),
				source: 100,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::NotFound)),
				retry: None,
			},
			Event::TrackEnded {
				track: name("v"),
				source: 100,
				closing: false,
				result: Err(Error::Dropped),
				delivered: false,
			},
			Event::Deadline {
				now: t0.saturating_add(LINGER),
			},
			Event::Forgotten { track: name("v") },
			Event::Unheld,
			Event::Held,
		];

		fn walk(front: &Front, alphabet: &[Event], depth: usize, keys: &mut usize) {
			// Rendered only when an event needs it: formatting dominates the walk.
			let mut before = None;
			for event in alphabet {
				// Ids are minted once per resolution, so a source can never resolve
				// while it is already serving; the alphabet reuses ids for brevity.
				if let Event::Resolved { result: Ok(source), .. } = event
					&& front.serving.map(|(serving, _)| serving) == Some(*source)
				{
					continue;
				}
				let mut next = front.clone();
				let actions = next.step(event.clone());
				*keys += 1;

				// Route-wide events skip the index update, so they must leave parked tracks alone.
				assert_index_matches_scan(&next);

				// An event that changes nothing produces nothing, except letting
				// go of a source the front never took.
				if !actions.iter().all(|action| matches!(action, Action::Detach { .. })) {
					// The cheap fields settle most events; the rest compare as rendered.
					let flags = |f: &Front| {
						(
							f.serving,
							f.serving_closing,
							f.upstream,
							f.resolved,
							f.armed,
							f.held,
							f.retiring,
							f.ended,
						)
					};
					let moved = flags(&next) != flags(front)
						|| next.parked != front.parked
						|| next.excluded != front.excluded
						|| next.tracks.len() != front.tracks.len();
					if !moved {
						let before = before.get_or_insert_with(|| format!("{front:?}"));
						assert_ne!(
							&format!("{next:?}"),
							before,
							"no-op event {event:?} produced {actions:?}"
						);
					}
				}
				// Nothing after the end.
				if front.ended() {
					assert!(actions.is_empty());
				}
				// A source is only ever asked for a track it has not refused.
				for action in &actions {
					if let Action::Query { track, source } = action {
						assert!(!next.tracks[track].refused.contains(source));
					}
				}
				// At most one takeover per track per event.
				let splices = actions
					.iter()
					.filter(|action| matches!(action, Action::Splice { .. }))
					.count();
				assert!(splices <= 1);
				// A Detach names a source the front no longer serves from.
				for action in &actions {
					if let Action::Detach { source, .. } = action {
						assert_ne!(next.serving.map(|(s, _)| s), Some(*source));
					}
				}
				// A retire is asked only of an idle front, and once until answered.
				if actions.iter().any(|action| matches!(action, Action::Retire)) {
					assert!(next.idle() && !front.retiring, "retired a front in use: {next:?}");
				}
				if depth > 1 {
					walk(&next, alphabet, depth - 1, keys);
				}
			}
		}

		let mut keys = 0;
		walk(&Front::new(LINGER), &alphabet, 5, &mut keys);
		assert!(keys > 100_000);
	}

	/// The newcomer refused the track, so it stays on the source the newcomer replaced.
	/// A third source still asks for it: every copy the front holds is older than it.
	#[test]
	fn a_new_source_queries_a_track_draining_an_older_one() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound)),
			retry: None,
		});
		front.step(Event::Selected {
			best: Some(remote(3)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::Resolved {
				route: 3,
				result: Ok(300),
			}),
			&[
				Action::Detach {
					source: 200,
					drain: false,
				},
				Action::Query {
					track: name("video"),
					source: 300,
				},
			],
		);
	}

	/// The newcomer refused the track, so it drained the incumbent's copy. Going unread
	/// parks the track and drops that copy, so a later refusal cannot put the track back
	/// on a copy nothing feeds any more.
	#[test]
	fn an_unread_track_lets_go_of_the_copy_it_drains() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound)),
			retry: None,
		});
		let t0 = Instant::now();
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now: t0,
			}),
			&[
				Action::Park { track: name("video") },
				Action::Arm {
					at: Some(t0.saturating_add(LINGER)),
				},
			],
		);
		front.step(Event::Selected {
			best: Some(remote(3)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 3,
			result: Ok(300),
		});
		front.step(Event::Wanted { track: name("video") });
		let actions = front.step(Event::TrackInfo {
			track: name("video"),
			source: 300,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound)),
			retry: None,
		});
		assert_ne!(
			front.tracks[&name("video")].state,
			TrackState::Spliced { source: 100 },
			"spliced to a copy the park dropped; actions {actions:?}"
		);
	}

	/// A track draining the incumbent while the newcomer's answer is pending goes unread:
	/// the copy it drains is parked at once, like any unread track's.
	#[test]
	fn a_draining_track_parks_its_copy_when_unread() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		let t0 = Instant::now();
		assert_actions(
			front.step(Event::Unwanted {
				track: name("video"),
				now: t0,
			}),
			&[
				Action::Park { track: name("video") },
				Action::Arm {
					at: Some(t0.saturating_add(LINGER)),
				},
			],
		);
	}

	/// A front that served ends `Unroutable` when its route leaves, after a challenger
	/// that never took over was refused.
	#[test]
	fn a_front_that_served_ends_unroutable() {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Err(Refusal {
				err: Error::Stream(crate::StreamError::Unroutable),
				standing: false,
			}),
		});
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
	}

	/// The serving source closed and the front reselected, but the pump still reads the
	/// closed source's copy. That copy ending cleanly ends the track: every source of
	/// the front serves one broadcast.
	#[test]
	fn a_closed_sources_clean_end_finishes_the_track() {
		let mut front = serving(remote(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Ok(()),
				delivered: true,
			}),
			&[Action::Finish { track: name("video") }],
		);
	}

	/// A draining copy ending cleanly while the serving source's query is in flight finishes
	/// the track, and asks that source again: finishing lets go of the query, and a group
	/// read still holding the track continues from the serving source's copy.
	#[test]
	fn a_drained_clean_end_reroutes_to_the_serving_source() {
		let mut front = serving(remote(1), 100);
		front.step(Event::SourceClosed { source: 100 });
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[Action::Query {
				track: name("video"),
				source: 200,
			}],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Ok(()),
				delivered: true,
			}),
			&[
				Action::Finish { track: name("video") },
				Action::Reroute {
					track: name("video"),
					source: 200,
				},
			],
		);
	}
}
