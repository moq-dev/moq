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
	/// Whether a track whose copy failed with a non-unroutable transient error may be
	/// asked for again through the route: a carried identity says the answer is the same
	/// stream. A minted one names the announcement, so only a lite-07 claim (`claim`)
	/// strands and asks again on `Unroutable`.
	pub carried: bool,
	/// Whether the route is a lite-07 claim, which the route layer keeps in the table
	/// through its debounce once its session closes (see [`Front::waiting`]) and updates
	/// in place on route moves, so an `Unroutable` answer strands even when minted.
	pub claim: bool,
	/// Whether the route drains ([`RouteInfo::draining`](crate::origin::RouteInfo::draining)),
	/// so no standby watches it: the subscription would hold up the relay leaving.
	pub draining: bool,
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
		result: Result<track::Info, track::Refusal>,
	},
	/// The spliced copy of a track ended: completed, or died. `delivered` is
	/// whether it was written past every copy of the track that failed before it; a
	/// copy that died without delivering refused the track, even one replaying what
	/// failed.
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
	/// `track`'s standby examined the route it watches for a judge's sweep ([`super::rival`]):
	/// on to the next, with its patience as it stands.
	Sweep { track: track::Key },
}

/// The route a track comes from; see [`Front::upstream`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Upstream {
	/// It was asked, and has no source yet.
	Asked,
	/// Its source, by id.
	Source(u64),
	/// None is left.
	None,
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
	/// The logical track failed for good, with the refusal it carries.
	Abort { track: track::Key, refusal: track::Refusal },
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
		route: u64,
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
	/// The most recent refusal, reported when every source has refused.
	refusal: Option<track::Refusal>,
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
	/// table to move, rather than ask that source again at once or end, unless the table
	/// already moved since it asked ([`Self::asked`]); a draining copy keeps feeding it
	/// meanwhile.
	stranded: Option<u64>,
	/// [`Front::moves`] when the track last asked a source for a copy. A route's loss can
	/// arrive after the table moved past it, on another stream than the route news, so a
	/// track the table moved under since it asked asks again at once rather than wait.
	asked: u64,
	/// How the track ended, once it did. It stays only until it goes unread for the linger.
	ended: Option<Ended>,
	/// The alternate route a standby moved the track to, whose source serves it instead of
	/// the serving one. While the track asks or reads a source, the route of that source.
	detour: Option<u64>,
	/// The routes the track moved off: none serves it again while the route it moved to does.
	demoted: BTreeSet<u64>,
	/// How many times its standby moved on, which picks the route it watches.
	turn: u32,
	/// How many times its standby moved on because neither route showed progress, which doubles
	/// its patience.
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
	/// How many times the routes were re-read ([`Event::Selected`]), the evidence a track a
	/// route lost waits for.
	moves: u64,
	/// How many of those moves left the serving route winning with no takeover pending and its
	/// claim still holding the path: the news a group its route lost waits for, as
	/// [`Self::unstrand`] asks again only for whole tracks.
	news: u64,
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

impl Event {
	/// The track it is about, if one.
	pub(super) fn track(&self) -> Option<&track::Key> {
		match self {
			Self::TrackAssigned { track, .. }
			| Self::TrackInfo { track, .. }
			| Self::TrackEnded { track, .. }
			| Self::Wanted { track }
			| Self::Unwanted { track, .. }
			| Self::Forgotten { track }
			| Self::Lagged { track }
			| Self::Quiet { track }
			| Self::Sweep { track } => Some(track),
			Self::Selected { .. }
			| Self::Resolved { .. }
			| Self::SourceClosed { .. }
			| Self::Deadline { .. }
			| Self::Held
			| Self::Unheld
			| Self::Retired
			| Self::Closed
			| Self::Alternates { .. }
			| Self::AlternateResolved { .. } => None,
		}
	}
}

impl Action {
	/// The track whose copy it moves, if one.
	pub(super) fn moves(&self) -> Option<&track::Key> {
		match self {
			Self::Query { track, .. }
			| Self::Splice { track, .. }
			| Self::Park { track }
			| Self::Reroute { track, .. }
			| Self::Conclude { track }
			| Self::Finish { track }
			| Self::Abort { track, .. } => Some(track),
			_ => None,
		}
	}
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
			moves: 0,
			news: 0,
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

	/// The source `name` comes from now that a route is selected: its detour's, or the serving
	/// one, whose copy may have yet to replace the one its readers read. While another route is
	/// asked to replace that, it has none.
	pub(super) fn upstream(&self, name: &track::Key) -> Upstream {
		let source = self.tracks.get(name).and_then(|track| self.track_source(track));
		let detoured = self.tracks.get(name).is_some_and(|track| track.detour.is_some());
		match source {
			_ if self.upstream.is_some() && !detoured => Upstream::Asked,
			Some(source) => Upstream::Source(source),
			None => Upstream::None,
		}
	}

	/// How many times the table moved while the serving route still won; see the field.
	pub(super) fn news(&self) -> u64 {
		self.news
	}

	/// The route the attached source came through, if any.
	pub(super) fn serving_route(&self) -> Option<u64> {
		self.serving.map(|(_, candidate)| candidate.route)
	}

	/// What the attached source's route is, if one is.
	pub(super) fn serving_candidate(&self) -> Option<Candidate> {
		self.serving.map(|(_, candidate)| candidate)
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
			| Event::Quiet { track }
			| Event::Sweep { track } => Some(track.clone()),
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
						asked: self.moves,
						detour: None,
						demoted: BTreeSet::new(),
						turn: 0,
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
			} => self.track_info(track, source, closing, result, &mut actions),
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
					track.turn = track.turn.saturating_add(1);
					track.explore = track.explore.saturating_add(1);
					actions.push(Action::Unwatch { track: name });
				}
			}
			// A sweep moves the standby on without doubling its patience: the route it left
			// proved nothing about how long the next takes.
			Event::Sweep { track: name } => {
				if let Some(track) = self.tracks.get_mut(&name)
					&& track.watching.take().is_some()
				{
					track.turn = track.turn.saturating_add(1);
					actions.push(Action::Unwatch { track: name });
				}
			}
		}
		// Every ask is made under the table as it stands now; see [`Track::asked`].
		for action in &actions {
			if let Action::Query { track, .. } | Action::Reroute { track, .. } = action
				&& let Some(track) = self.tracks.get_mut(track)
			{
				track.asked = self.moves;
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
		self.moves += 1;
		let serving_route = self.serving.map(|(_, serving)| serving.route);
		if let Some(best) = &best {
			self.refresh_draining(best);
		}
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
				} else {
					self.news += 1;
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
			kio::sim_sometimes!("a route is replaced while it serves");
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
		result: Result<track::Info, track::Refusal>,
		actions: &mut Vec<Action>,
	) {
		if self.alternate_route(source).is_some() {
			self.alternate_info(
				name,
				source,
				closing,
				result.map_err(|refusal| refusal.error().clone()),
				actions,
			);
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
				Err(refusal) => Err(refusal.error().clone()),
			};
			match verdict {
				Ok(()) => {
					track.stranded = None;
					actions.push(Action::Splice { track: name, source });
				}
				Err(_) if closing => {}
				// The route lost it: ask again once the table moves, as for an open track. A
				// local or non-claim minted route's word is the verdict, as it is there, and
				// a claim that lost the path has the last word unless a replacement is on its
				// way.
				Err(err) if err.unroutable() && strands && !concludes => self.strand(name, source, actions),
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
				Some(expected) if *expected != info => Err(Error::Stream(crate::StreamError::NotSupported).into()),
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
					self.strand(name, source, actions);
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
					refusal: err.into(),
				});
			}
			// Died before producing anything: a refusal.
			Err(err) => self.refuse(name, source, closing, err.into(), actions),
		}
	}

	/// Record that `source` will not serve `name`, then either ask another
	/// source or, when the serving source itself refused, abort the track.
	fn refuse(
		&mut self,
		name: track::Key,
		source: u64,
		closing: bool,
		refusal: track::Refusal,
		actions: &mut Vec<Action>,
	) {
		let strands = self.strands();
		let claim_lost = self.claim_lost();
		let serving = self.serving.is_some_and(|(serving, _)| serving == source);
		let track = self.tracks.get_mut(&name).expect("refusing a known track");
		track.state = TrackState::Idle;
		// A closing source's answer is not a verdict: it is on its way out and its
		// replacement is asked afresh. It is still what ended the track if nothing replaces
		// the source, unless an earlier loss did.
		if closing {
			track.lost.get_or_insert_with(|| refusal.error().clone());
			return;
		}
		// A route that lost the content says nothing of the track: wait for another of its
		// identity, keeping a draining copy meanwhile. A replaced source's loss leaves the
		// track to the serving one, whose own answer stands.
		// Unless the claim's identity lost the path: a claim's refusal is final, and nothing
		// else of the identity answers for it. A track that delivered still waits, as
		// [`Self::refuse_stranded`] leaves it.
		if refusal.error().unroutable() && strands && !(claim_lost && serving && track.lost.is_none()) {
			if serving {
				// Kept for the track's end, should the route's identity lose the path.
				track.refusal = Some(refusal);
				self.read_back(&name);
				self.strand(name.clone(), source, actions);
				self.escape(name, actions);
			} else if !self.read_back(&name) {
				self.redispatch(name, actions);
			}
			return;
		}
		track.refused.insert(source);
		track.refusal = Some(match track.lost.take() {
			Some(lost) => lost.into(),
			None => refusal,
		});
		// A source being replaced still serves it: keep reading that copy, and the
		// refusal stands once it runs out.
		if !self.read_back(&name) {
			self.fail_over(name, actions);
		}
	}

	/// Move `name`, stranded with no copy left to read, to the first alternate its standby may take
	/// that is attached, if any, rather than wait for the table to move.
	fn escape(&mut self, name: track::Key, actions: &mut Vec<Action>) {
		let track = self.tracks.get(&name).expect("moving a known track");
		let (TrackState::Idle, Some(from)) = (&track.state, self.serving_route()) else {
			return;
		};
		let alternate = (self.standby_routes(&name, track).into_iter())
			.find_map(|route| self.alternate_source(route).map(|source| (route, source)));
		if let Some((route, source)) = alternate {
			self.detour(name, from, route, source, actions);
		}
	}

	/// Return `name`, whose query failed, to the copy it left, if that still drains: read again on
	/// the route it came from, which is no longer demoted. A copy whose source is still held, on
	/// an alternate route or as the serving one, drains no longer, so its end is the track's to
	/// recover from; a detached one still runs out. Whether there was one.
	fn read_back(&mut self, name: &track::Key) -> bool {
		let track = self.tracks.get(name).expect("returning a known track");
		let Some(source) = track.draining else {
			return false;
		};
		let detour = self.alternate_route(source);
		let held = detour.is_some() || self.serving() == Some(source);
		let route = detour.or(self.serving_route());
		let track = self.tracks.get_mut(name).expect("returning a known track");
		track.state = TrackState::Spliced { source };
		track.detour = detour;
		if held {
			track.draining = None;
		}
		if let Some(route) = route {
			track.demoted.remove(&route);
		}
		true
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
			let refusal = track.refusal.clone().unwrap_or(track::Refusal::Absent);
			track.ended = Some(Ended::Aborted);
			actions.push(Action::Abort { track: name, refusal });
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
	/// lite-07 claim (even carrying a minted identity bridged from lite-06) still moves its
	/// table across route updates and debounces, whereas a non-claim minted route has no
	/// other route or table update to wait for.
	fn strands(&self) -> bool {
		self.serving
			.is_some_and(|(_, candidate)| (candidate.carried || candidate.claim) && !candidate.local)
	}

	/// Whether the serving source is a claim whose identity lost the path: its refusal is
	/// final, since the draft never retries a claim's refusal on another route, and the
	/// winner's requesters resolve it on a front of their own.
	pub(super) fn claim_lost(&self) -> bool {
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
				.get_or_insert_with(|| Error::Stream(crate::StreamError::Unroutable).into());
			if track.state == TrackState::Idle {
				idle.push(name.clone());
			}
		}
		for name in idle {
			self.redispatch(name, actions);
		}
	}

	/// Leave `name` waiting on `source`, whose route lost it, until the table moves. A table
	/// that moved since the track asked already did: that news came before the loss, and
	/// waiting for more would wait for good, so it asks `source` again now, as
	/// [`Self::selected`] would. A switch under way asks its new source anyway.
	fn strand(&mut self, name: track::Key, source: u64, actions: &mut Vec<Action>) {
		let track = self.tracks.get_mut(&name).expect("stranding a known track");
		track.stranded = Some(source);
		if track.asked != self.moves && self.upstream.is_none() {
			self.ask_again(name, source, actions);
		}
	}

	/// Ask the serving source again for every track it lost as unroutable.
	fn unstrand(&mut self, actions: &mut Vec<Action>) {
		let Some((source, _)) = self.serving else {
			return;
		};
		let stranded: Vec<track::Key> = (self.tracks.iter())
			.filter(|(_, track)| track.stranded == Some(source))
			.map(|(name, _)| name.clone())
			.collect();
		for name in stranded {
			self.ask_again(name, source, actions);
		}
	}

	/// Ask the serving `source` again for `name`, stranded on it. One read from another copy
	/// leaves its detour and drains that copy until the answer, as during any handover.
	fn ask_again(&mut self, name: track::Key, source: u64, actions: &mut Vec<Action>) {
		let serving_closing = self.serving_closing;
		let track = self.tracks.get_mut(&name).expect("asking a known track again");
		track.stranded = None;
		match track.state {
			TrackState::Spliced { source: copy }
				if copy != source && track.wanted && track.ended.is_none() && !serving_closing =>
			{
				track.draining = Some(copy);
				track.detour = None;
				track.state = TrackState::Querying { source };
				actions.push(Action::Query { track: name, source });
			}
			// A finished track asks for a rerouted copy anew; its state stays as it lingers.
			_ if track.ended == Some(Ended::Finished) => {
				if !serving_closing {
					actions.push(Action::Reroute { track: name, source });
				}
			}
			_ => self.redispatch(name, actions),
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

	/// Take whether `route` drains now, if it is the serving route or the one being asked: each
	/// was copied from the table when selected, and may start draining since.
	fn refresh_draining(&mut self, route: &Candidate) {
		let serving = self.serving.as_mut().map(|(_, serving)| serving);
		for held in serving.into_iter().chain(self.upstream.as_mut()) {
			if held.route == route.route {
				held.draining = route.draining;
			}
		}
	}

	/// The route `track` keeps a standby on: the best route of the identity other than the one
	/// it reads, past those that drain or whose source refused it, moved on once per
	/// [`Event::Quiet`]. A track that moved off the serving route watches it like any other. A
	/// route it moved off comes last, never excluded: comparison alone keeps the track where it
	/// is while the route it reads delivers, and a track whose new route stalls too can still
	/// move back. Only a read payload track has one, while a serving source stands: a metadata
	/// reader never branches into standbys of its own. The driver subscribes the standby only
	/// while the track has a payload subscription, so a relay whose only reader of the track is
	/// a downstream standby, which holds the track for its info alone, subscribes none.
	fn standby_route(&self, name: &track::Key, track: &Track) -> Option<u64> {
		let candidates = self.standby_routes(name, track);
		let index = usize::try_from(track.turn).unwrap_or(usize::MAX) % candidates.len().max(1);
		candidates.get(index).copied()
	}

	/// The routes `track`'s standby takes turns on, in turn; see [`Self::standby_route`].
	fn standby_routes(&self, name: &track::Key, track: &Track) -> Vec<u64> {
		if !self.standby || name.meta || !track.wanted || track.ended.is_some() || self.serving_closing {
			return Vec::new();
		}
		let Some((_, serving)) = &self.serving else {
			return Vec::new();
		};
		let reading = track.detour.unwrap_or(serving.route);
		let (fresh, demoted): (Vec<u64>, Vec<u64>) = std::iter::once(serving)
			.chain((self.alternates.iter()).filter(|candidate| candidate.route != serving.route))
			.filter(|candidate| !candidate.draining)
			.map(|candidate| candidate.route)
			.filter(|route| *route != reading && !track.shunned.contains(route))
			.filter(|route| self.held_alternates.get(route) != Some(&Alternate::Spent))
			.partition(|route| !track.demoted.contains(route));
		fresh.into_iter().chain(demoted).collect()
	}

	/// The routes `name`'s standby takes turns on: what a judge's sweep waits for it to examine
	/// ([`super::rival::Examined`]).
	pub(super) fn standby_candidates(&self, name: &track::Key) -> Vec<u64> {
		(self.tracks.get(name)).map_or_else(Vec::new, |track| self.standby_routes(name, track))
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
		for route in &routes {
			self.refresh_draining(route);
		}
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
		self.detour(name, from, route, source, actions);
	}

	/// Ask `source`, the alternate `route`'s, for `name`, which leaves the route `from`.
	fn detour(&mut self, name: track::Key, from: u64, route: u64, source: u64, actions: &mut Vec<Action>) {
		let track = self.tracks.get_mut(&name).expect("moving a known track");
		// A route it moves back to, on the same evidence, is demoted no longer.
		track.demoted.remove(&route);
		track.demoted.insert(from);
		track.detour = Some(route);
		track.turn = 0;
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
					refusal: err.into(),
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
		let track = self.tracks.get_mut(&name).expect("reverting a known track");
		track.shunned.extend(route);
		if !self.read_back(&name) {
			let track = self.tracks.get_mut(&name).expect("reverting a known track");
			track.state = TrackState::Idle;
			track.detour = None;
			track.demoted.clear();
			self.redispatch(name, actions);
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
					idle.push((name.clone(), false));
				}
				// A move in flight: the copy it left still serves, from its own route, and the
				// serving source is asked again once that is all there is.
				TrackState::Querying { source: asked } if asked == source => {
					track.state = TrackState::Idle;
					idle.push((name.clone(), true));
				}
				_ => {}
			}
		}
		for (name, asking) in idle {
			if !(asking && self.read_back(&name)) {
				self.redispatch(name, actions);
			}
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
					Some((route, source)) => Action::Watch {
						track: name,
						route,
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

	/// Each track's counted uses are what it uses now, each used route is held, a track asking or
	/// reading a source does so on that source's route, and a copy read from a source still held
	/// is not also draining.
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
				let route = self.alternate_route(source);
				assert_eq!(
					track.detour, route,
					"{name:?} asks or reads source {source} off its route"
				);
				if track.state == (TrackState::Spliced { source })
					&& (route.is_some() || self.serving() == Some(source))
				{
					assert_eq!(
						track.draining, None,
						"{name:?} drains a copy while reading source {source}"
					);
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
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct StandbyBench {
	front: Front,
	next: u64,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl StandbyBench {
	/// `tracks` read tracks, spliced and watching, on a front with `alternates` alternates.
	pub(crate) fn new(tracks: usize, alternates: usize) -> Self {
		let route = |route| Candidate {
			route,
			local: false,
			carried: true,
			claim: false,
			draining: false,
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
mod tests;
