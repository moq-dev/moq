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
		}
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
			| Event::Forgotten { track } => Some(track.clone()),
			_ => None,
		};
		let before = touched.as_ref().and_then(|name| self.parked_at(name));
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
				self.tracks.insert(
					track,
					Track {
						state: TrackState::Parked { since: now },
						refused: HashSet::new(),
						refusal: None,
						lost: None,
						closed: None,
						wanted: false,
						ended: None,
						draining: None,
						stranded: None,
					},
				);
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
				self.tracks.remove(&track);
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
		let Some((source, _)) = self.serving else {
			return;
		};
		let track = self.tracks.get_mut(&name).expect("dispatching a known track");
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
		if self.serving_closing {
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

#[cfg(test)]
mod tests;
