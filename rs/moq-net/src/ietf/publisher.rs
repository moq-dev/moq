use crate::driver::Transport;
use crate::path::Rejoin as _;
use crate::transport::poll::Session as _;
use crate::{frame, group, origin, track};
use std::{
	collections::{HashMap, VecDeque},
	ops::Bound,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use crate::transport::poll::SendGroup as _;
use crate::transport::poll::{GroupOf, SendOptions};

use crate::{
	DecodeError, Error, StreamError,
	coding::{Encode as _, Stream, StreamCodes as _, Writer},
	ietf::{self, Control, EndLocation, FetchHeader, FetchType, Filter, Location, RequestId},
	priority::{Priority, PriorityHandle, PriorityQueue},
	track::{Order, Subscription},
};

use super::{Message, Version, cluster, error::request, peer};

/// A track lookup may fail because our upstream credential expired. Only local
/// admission can tell the reader that its own token expired.
fn track_failure(err: &Error) -> &Error {
	if super::error::token_expired(err) {
		&Error::Stream(StreamError::Internal)
	} else {
		err
	}
}

/// The REQUEST_ERROR refusing a SUBSCRIBE with `err`. Its Retry Interval is `retry` when an
/// upstream refusal asked for one, and derived from `err` otherwise.
fn subscribe_refusal<'a>(
	err: &Error,
	reason: &'a str,
	version: Version,
	retry: Option<Duration>,
) -> ietf::RequestError<'a> {
	let mut error = ietf::RequestError::refuse(err, request::Kind::Subscribe, reason, version);
	if let Some(retry) = retry {
		error.retry_interval = u64::try_from(retry.as_millis()).unwrap_or(u64::MAX);
	}
	error
}

/// Serve at the subscriber's priority, bounded by the publisher's max age alone.
fn serving_subscription(subscriber_priority: u8) -> Subscription {
	Subscription {
		// History from the oldest group: this draft's SUBSCRIBE carries no Max Age.
		ranges: vec![track::Range::ALL.with_priority(super::priority::from_wire(subscriber_priority))],
		// SUBSCRIBE_OK names the live edge, which a relay learns only from its upstream's
		// answer: never from its cache, nor from an edge reported before.
		feed: true,
		..Default::default()
	}
}

/// A track of its own describing the datagram track `name` with `info`, through which a
/// datagram-only name is answered as this draft answers any track.
fn datagram_answer(name: &str, info: &crate::datagram::Info) -> track::Producer {
	crate::broadcast::Producer::new(crate::broadcast::Info::default())
		.create_track(
			name,
			track::Info::default()
				.with_timescale(info.timescale)
				.with_priority(info.priority),
		)
		.expect("a fresh broadcast holds no track")
}

/// Resolve the name's datagram half, holding demand only on a local publication.
fn serving_datagrams(
	request: &SubscribeRequest,
	broadcast: &crate::broadcast::Consumer,
) -> Option<crate::datagram::Consumer> {
	if request.publisher.session.max_datagram_size() == 0 {
		return None;
	}
	let mut datagrams = if broadcast.has_local_datagrams() {
		broadcast.datagrams(&request.msg.track_name).ok()
	} else {
		broadcast.datagrams_live(&request.msg.track_name)
	}?;
	if broadcast.has_local_datagrams() {
		datagrams.set_priority(super::priority::from_wire(request.msg.subscriber_priority));
	}
	Some(datagrams)
}

/// The Track Properties an answer describing the track carries: SUBSCRIBE_OK,
/// TRACK_STATUS_OK, and FETCH_OK. Empty when the requester opted out with
/// INCLUDE_PROPERTIES=0, which keeps the block present but empty.
///
/// The timescale declares the units of the track's Group IDs, which are its groups' starts.
/// A draft without room for a property drops it on encode.
///
/// Fails with [`StreamError::NotSupported`] for Immutable Properties the draft cannot carry:
/// rewriting them for its encoding would break them, and forwarding them unchanged would
/// change their meaning.
fn track_properties(
	info: &track::Info,
	wanted: bool,
	version: Version,
	negotiated: bool,
) -> Result<ietf::Properties, Error> {
	let compressed = info.compressed() && negotiated;
	super::flate::egress(info, compressed)?;
	let mut plain = info.clone();
	if !compressed {
		plain.compression = crate::track::Compression::None;
	}
	let info = &plain;
	if !wanted {
		return Ok(ietf::Properties::default());
	}
	let restated = ietf::Properties::restated(info);
	let Some(track) = info.properties.as_deref() else {
		return Ok(restated);
	};
	let mut unknown = track.values.clone();
	// Between draft-18 and draft-22, forwarding 0x06 would give it a different meaning, as for object
	// properties. A mutable one is dropped; a sealed one is refused.
	if super::object::has_delivery_timeout(track.version) != super::object::has_delivery_timeout(version) {
		if track.sealed().any(|id| id == 0x06) {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		unknown.retain(|property| property.id != 0x06);
	}
	Ok(ietf::Properties { unknown, ..restated })
}

/// The rendezvous cap is zero, but asking to wait still makes a missing publisher a timeout.
/// Once the broadcast resolves, a missing track is the publisher's answer and stays DOES_NOT_EXIST.
/// `None` when `error` stands.
fn rendezvous_error(error: &Error, requested: bool, resolved: bool) -> Option<Error> {
	let missing = match error {
		Error::Stream(StreamError::Unroutable) => true,
		Error::Stream(StreamError::NotFound) => !resolved,
		_ => false,
	};
	(requested && missing).then_some(Error::Timeout)
}

#[cfg_attr(
	target_pointer_width = "64",
	expect(
		clippy::large_enum_variant,
		reason = "returned from one poll and matched at once, so its size never sits in a task"
	)
)]
enum FillStep {
	Batch,
	Partial(frame::Consumer),
	Done,
}

/// Where a fetch object sits relative to the one written before it on the same stream.
#[derive(Clone, Copy)]
enum FetchPrior {
	/// The first object on the stream.
	None,
	/// The next object of the same group.
	Same(Option<u64>),
}

/// The span a FETCH answers, as a standalone FETCH spells it.
#[derive(Clone, Copy)]
struct FetchRange {
	/// The first Location.
	start: Location,
	/// The exclusive end: End Object 0 includes the whole End Group.
	end: Location,
}

impl FetchRange {
	/// The first Object ID read from group `key`.
	fn skip(&self, key: u64) -> u64 {
		match key == self.start.group {
			true => self.start.object,
			false => 0,
		}
	}

	/// The exclusive Object ID bound in group `key`, or `None` to read it whole.
	fn until(&self, key: u64) -> Option<u64> {
		(key == self.end.group && self.end.object > 0).then_some(self.end.object)
	}
}

/// A FETCH resolved against its track, with the group it ends with, none of it read.
struct PreparedFetch {
	/// Ends with the newest group it holds, which keys never produced may put short of the
	/// end asked for.
	range: FetchRange,
	/// The end asked for.
	requested: Location,
	/// The track's info, which FETCH_OK describes and whose units stamp the objects.
	info: track::Info,
	/// The range's last group, settled: FETCH_OK says where the answer ends.
	last: group::Consumer,
	/// Where the groups below the last come from, read only once the stream reaches them.
	below: Option<RangeSource>,
	settled: FetchSettle,
}

enum FetchSettle {
	/// One past the finished group's last object.
	Finished(u64),
	/// The requested exclusive end, already within the live group's held objects.
	Bounded(u64),
	/// One past the Largest Object this answer snapshots from the live group.
	Capped(u64),
}

/// Resolves a one-group FETCH and learns where its group ends before FETCH_OK promises it,
/// without reading the objects: they stream after FETCH_OK. A live group is answered only
/// for a range that ends at or below its live edge.
struct PrepareFetch {
	range: FetchRange,
	largest_filter: Option<Filter>,
	joined: bool,
	priority: i8,
	compression: bool,
	/// The whole group, when the request names it. Asking for the group needs nothing from
	/// the track's info, only judging and answering it: a relay's FETCH goes upstream
	/// alongside the request for the info, driven while that resolves.
	ahead: Option<Ahead>,
	info: track::Resolving,
	state: PrepareFetchState,
}

#[kio::machine(self.state: PrepareFetchState)]
impl PrepareFetch {
	fn new(
		track: &track::Consumer,
		range: FetchRange,
		largest_filter: Option<Filter>,
		joined: bool,
		priority: i8,
		compression: bool,
	) -> Self {
		let ahead = (largest_filter.is_none() && range.start.group == range.end.group).then(|| {
			Ahead::Fetching(track.fetch_group(
				range.start.group,
				group::Fetch {
					priority,
					..Default::default()
				},
			))
		});
		Self {
			range,
			largest_filter,
			joined,
			priority,
			compression,
			ahead,
			info: track.info().into_inner(),
			state: PrepareFetchState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter, track: &track::Consumer) -> Poll<Result<PreparedFetch, (Error, String)>> {
		let resolved = wait!(Info => {
			if let Some(ahead) = &mut self.ahead {
				ahead.poll(waiter);
			}
			self.info.poll_ok(waiter)
		});
		resolved.map_err(with_reason)?;
		let judged: FetchRange = self.judge(track)?;
		let mut find: FindLast =
			FindLast::new(track, judged, self.priority, self.compression, self.ahead.take()).map_err(with_reason)?;
		let (info, range, below, found): (track::Info, FetchRange, Option<RangeSource>, group::Consumer) =
			wait!(Find => find.poll(waiter, track).map(|found| self.found(track, found))).map_err(with_reason)?;
		// Parked past every frame, so the group's paced ingest runs on while this waits for
		// its end rather than stalling on a reader that takes nothing.
		let mut past: group::Consumer = found.clone().with_range(u64::MAX..);
		let settled = wait!(Settle => {
			let _ = past.poll_next_frame(waiter);
			poll_settle(waiter, track, range, found, self.joined, self.largest_filter.is_some())
		})?;
		Poll::Ready(Ok(PreparedFetch {
			range,
			requested: self.range.end,
			info,
			last: found.clone(),
			below,
			settled,
		}))
	}

	/// The range as its last group ends it, and where the groups below that one come from.
	fn found(
		&self,
		track: &track::Consumer,
		found: Result<(track::Info, u64, group::Consumer), Error>,
	) -> Result<(track::Info, FetchRange, Option<RangeSource>, group::Consumer), Error> {
		let (info, last, group) = found?;
		// `judge` left the range it judged here. One ending in keys never produced ends with
		// its last group, read whole.
		let range = match last < self.range.end.group {
			true => FetchRange {
				start: self.range.start,
				end: Location { group: last, object: 0 },
			},
			false => self.range,
		};
		let groups = range.start.group..last;
		let below = RangeSource::new(track, groups, self.priority, self.compression, Missing::Refuse)?;
		Ok((info, range, below, group))
	}

	/// Judge the range against the track, now that its info resolved.
	fn judge(&mut self, track: &track::Consumer) -> Result<FetchRange, (Error, String)> {
		let range = &mut self.range;
		if self.joined && range.start.group != range.end.group {
			return Err(with_reason(Error::Stream(StreamError::NotSupported)));
		}
		let largest = fetch_largest(track, self.joined);
		let reported = self.largest_filter.and_then(|_| track.reported_frame());
		if let Some(filter) = self.largest_filter {
			// A moq-transport upstream's Largest Object moves past what this copy holds without
			// saying so, so only a track ended at its newest group fixes it here.
			if track.is_moq_transport_upstream() && !ends_at_latest(track) {
				return Err((
					Error::Stream(StreamError::NotSupported),
					"FETCH relative to Largest Object of a live moq-transport upstream".into(),
				));
			}
			let Some(largest) = largest else {
				return Err((
					Error::Stream(StreamError::NotSupported),
					"FETCH relative to Largest Object needs a known publisher edge".into(),
				));
			};
			// A newer reported group can change Largest Object unless every group from it down
			// to the held one is proven to hold no objects.
			if reported.is_some_and(|reported| {
				reported.group > largest.group
					&& (reported.frame != 0 || !proven_empty(track, largest.group, reported.group))
			}) {
				return Err((
					Error::Stream(StreamError::NotSupported),
					"FETCH relative to Largest Object needs the upstream group".into(),
				));
			}
			range.start = match filter {
				Filter::Unfiltered => Location { group: 0, object: 0 },
				Filter::NextObject => Location {
					group: largest.group,
					object: largest.object.saturating_add(1),
				},
				// Counting further back would be group arithmetic on keys that are starts.
				Filter::Relative(groups @ (0 | 1)) => Location {
					group: largest.group.saturating_add(1).saturating_sub(groups),
					object: 0,
				},
				Filter::Relative(_) => {
					return Err((
						Error::Stream(StreamError::NotSupported),
						"FETCH counting groups back from Largest Object".into(),
					));
				}
				Filter::Absolute { start, .. } => start,
			};
			range.end = Location {
				group: largest.group,
				object: 0,
			};
		}
		if let Some(largest) = largest {
			// A start past Largest Object in a group the cache holds is refused INVALID_RANGE
			// (draft-22 section 9.11), rather than waiting on the live group. A group past every
			// one held does not exist yet.
			if (range.start.group, range.start.object) > (largest.group, largest.object) {
				// A copy that can't prove its last moq-timestamp ID holds only a lower bound on it,
				// so a start past that bound in its group may name a published object it can't
				// serve by ID, or bound by an end it can trust.
				let uncertain = range.start.group == largest.group
					&& track
						.peek_group(largest.group)
						.and_then(|group| group.last_object_edge())
						.is_some_and(|edge| {
							edge.estimated
								|| reported.is_some_and(|reported| {
									reported.group == largest.group && edge.next_frame <= reported.frame
								})
						});
				if uncertain {
					return Err((
						Error::Stream(StreamError::NotSupported),
						"start past a Largest Object this copy cannot prove".into(),
					));
				}
				let held = range
					.start
					.group
					.checked_add(1)
					.is_some_and(|end| !track.cached_groups(range.start.group..end).is_empty());
				return Err(match held {
					true => (Error::InvalidRange, "start past Largest Object".into()),
					false => with_reason(Error::Stream(StreamError::NotFound)),
				});
			}
		}
		Ok(*range)
	}
}

/// The track's Largest Object as a FETCH is answered against it. The cache's newest object
/// is Largest Object while a live feed writes the track, or once the track ended at its
/// newest group. A fetch-only copy retains its publisher's report independently. A joining
/// FETCH ends where its subscription starts instead.
fn fetch_largest(track: &track::Consumer, joined: bool) -> Option<Location> {
	let known = track.is_live() || ends_at_latest(track);
	let has_reported = track.reported_object().is_some();
	match !joined && (known || has_reported) {
		true => held_edge(track).largest,
		false => None,
	}
}

/// Whether the track ended just past its newest group, so nothing newer can arrive.
fn ends_at_latest(track: &track::Consumer) -> bool {
	track
		.final_key()
		.is_some_and(|end| Some(end) == track.latest_key().map(|latest| latest + 1))
}

/// Whether every group in `after + 1..=upto` is proven to hold no objects: a whole group this
/// copy holds that finished empty, or a key the publisher declared it never produced. A key
/// this copy knows nothing about, such as one still in flight upstream, is not proof.
/// Declared skip runs are jumped whole, so a peer-chosen gap costs one step per run or group.
fn proven_empty(track: &track::Consumer, after: u64, upto: u64) -> bool {
	let mut key = upto;
	while key > after {
		let skipped = key.checked_add(1).map_or(0, |next| track.skipped_below(next));
		if skipped > 0 {
			key = key.saturating_sub(skipped);
		} else if track.peek_group(key).is_some_and(|group| group.is_finished_empty()) {
			key -= 1;
		} else {
			return false;
		}
	}
	true
}

/// A refusal's error with its reason phrase.
fn with_reason(err: Error) -> (Error, String) {
	let reason = err.to_string();
	(err, reason)
}

/// A whole-group fetch made before the track's info resolved.
enum Ahead {
	Fetching(kio::Pending<track::Fetching>),
	Fetched(Result<group::Consumer, Error>),
}

impl Ahead {
	fn poll(&mut self, waiter: &kio::Waiter) {
		if let Self::Fetching(fetching) = self
			&& let Poll::Ready(result) = kio::Task::poll(&mut **fetching, waiter)
		{
			*self = Self::Fetched(result);
		}
	}
}

/// Settle the bounds FETCH_OK can promise without waiting for an open live group to end.
/// An older group still arriving can finish, and an implicit Largest Object request on
/// an origin or moq-lite copy can end at the live edge.
fn poll_settle(
	waiter: &kio::Waiter,
	track: &track::Consumer,
	range: &FetchRange,
	group: &group::Consumer,
	joined: bool,
	largest_filter: bool,
) -> Poll<Result<FetchSettle, (Error, String)>> {
	let key = range.end.group;
	match group.poll_closed(waiter) {
		// FETCH objects carry no status, so a status object only bounds the frames before it.
		Poll::Ready(Ok(())) => {
			let end = match group.end_object().filter(|_| group.wire().is_some()) {
				Some(end) => end.id,
				None => group_last_id(group).map_or(0, |last| last.saturating_add(1)),
			};
			return Poll::Ready(Ok(FetchSettle::Finished(end)));
		}
		Poll::Ready(Err(err)) => return Poll::Ready(Err(with_reason(err))),
		Poll::Pending => {}
	}
	let object = group.last_object_edge();
	let local_edge = object.as_ref().map_or(0, |object| object.id.saturating_add(1));
	if let Some(until) = range.until(key).filter(|until| *until <= local_edge) {
		return Poll::Ready(Ok(FetchSettle::Bounded(until)));
	}
	// A joining FETCH ends where its subscription starts, at the saved Largest Object, so
	// its prefix is still arriving rather than live.
	if joined || !track.is_live() {
		return Poll::Pending;
	}
	let live = held_edge(track);
	let reported = largest_filter.then(|| track.reported_frame()).flatten();
	if live
		.latest
		.max(reported.map(|reported| reported.group))
		.is_some_and(|latest| key < latest)
	{
		return Poll::Pending;
	}
	if largest_filter && !track.is_moq_transport_upstream() {
		let Some(object) = object else {
			return Poll::Pending;
		};
		// moq-lite reports frame ordinals, which may be lower than their timestamp Object IDs.
		if live
			.largest
			.is_some_and(|largest| largest.group == key && largest.object >= local_edge)
			|| reported.is_some_and(|reported| reported.group == key && object.next_frame <= reported.frame)
		{
			return Poll::Pending;
		}
		if local_edge > range.skip(key) && !object.estimated {
			return Poll::Ready(Ok(FetchSettle::Capped(local_edge)));
		}
	}
	Poll::Ready(Err((
		Error::Stream(StreamError::NotSupported),
		"FETCH of a live group must end below its live edge".into(),
	)))
}

struct FetchObjectInfo<'a> {
	key: u64,
	object: u64,
	prior: FetchPrior,
	/// The track's Publisher Priority on the wire, which the first object states for all.
	priority: u8,
	inflated: Option<u64>,
	/// `None` preserves relayed properties verbatim; `Some(tie)` rewrites/strips `TIMESTAMP_TIE`.
	tie: Option<Option<u64>>,
	version: Version,
	fields: Option<&'a crate::model::object::Fields>,
	/// The draft the track's publisher spoke, which serialized `fields`.
	source: Option<Version>,
}

fn fetch_prior(prior: Option<u64>, object: u64) -> Result<FetchPrior, Error> {
	let Some(prior) = prior else {
		return Ok(FetchPrior::None);
	};
	let step = object
		.checked_sub(prior)
		.filter(|step| *step > 0)
		.ok_or(Error::MalformedTrack)?;
	Ok(FetchPrior::Same((step != 1).then_some(step)))
}

/// Finds group `key` of a track for a FETCH from object `skip`, without reading it.
///
/// This is a [`track::Consumer::fetch_group`], so a relay fetches a miss upstream. The
/// track's info resolves first, as it would for a SUBSCRIBE; `ahead` is the whole group
/// already asked for, used for a miss.
struct FindFetch {
	key: u64,
	skip: u64,
	priority: i8,
	compression: bool,
	/// Held until the group is found, even when the find asks for its own part of the group.
	ahead: Option<Ahead>,
	state: FindFetchState,
}

#[expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")]
enum FindFetchState {
	/// Resolving the track's info.
	Info(track::Resolving),
	/// Waiting for the group.
	Fetch {
		info: track::Info,
		fetching: kio::Pending<track::Fetching>,
	},
	Done,
}

impl FindFetch {
	fn new(
		track: &track::Consumer,
		key: u64,
		skip: u64,
		priority: i8,
		compression: bool,
		ahead: Option<Ahead>,
	) -> Self {
		Self {
			key,
			skip,
			priority,
			compression,
			ahead,
			state: FindFetchState::Info(track.info().into_inner()),
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		track: &track::Consumer,
	) -> Poll<Result<(track::Info, group::Consumer), Error>> {
		let res = ready!(self.poll_find(waiter, track));
		self.state = FindFetchState::Done;
		Poll::Ready(res.map(|(info, group)| match self.compression {
			true => (info, group.compressed()),
			false => (info, group),
		}))
	}

	fn poll_find(
		&mut self,
		waiter: &kio::Waiter,
		track: &track::Consumer,
	) -> Poll<Result<(track::Info, group::Consumer), Error>> {
		loop {
			match &mut self.state {
				FindFetchState::Info(resolving) => {
					let info = ready!(resolving.poll_ok(waiter))?;
					let cached = track.peek_group(self.key);
					let wire = cached.as_ref().and_then(|group| group.wire());
					// Relayed Object IDs need not match ordinals, so a relayed copy is found from
					// its first frame. A timed moq-lite or local copy derives its IDs from the
					// timestamps, and an offset one cannot prove those before it, so it is
					// fetched whole from frame 0 instead.
					let timed = info.timescale.is_some();
					if wire.as_ref().is_some_and(|wire| !wire.fetchable())
						|| cached.as_ref().is_some_and(|group| misses_head(group, self.skip))
					{
						return Poll::Ready(Err(Error::Stream(StreamError::NotSupported)));
					}
					let frame_start = match (&wire, &cached) {
						(Some(_), Some(group)) => self.skip.min(group.first_frame()),
						(None, Some(group)) if timed && group.first_frame() > 0 => 0,
						(None, Some(group)) if timed => group.timed_frame(self.skip).unwrap_or(0),
						(None, Some(_)) => self.skip,
						(_, None) => 0,
					};
					let fetching = match self.ahead.take_if(|_| frame_start == 0) {
						Some(Ahead::Fetched(result)) => return Poll::Ready(result.map(|group| (info, group))),
						Some(Ahead::Fetching(fetching)) => fetching,
						None => track.fetch_group(
							self.key,
							group::Fetch {
								priority: self.priority,
								frame_start,
								..Default::default()
							},
						),
					};
					self.state = FindFetchState::Fetch { info, fetching };
				}
				FindFetchState::Fetch { info, fetching } => {
					let group = ready!(kio::Task::poll(&mut **fetching, waiter))?;
					return Poll::Ready(Ok((info.clone(), group)));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				FindFetchState::Done => panic!("polled after it resolved"),
			}
		}
	}
}

/// Finds the group a range FETCH ends with, which FETCH_OK settles on before any group is
/// written: the newest group the range reaches, past which its keys were never produced.
#[expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")]
enum FindLast {
	/// A one-group range, found as a one-group FETCH is.
	Single(FindFetch),
	/// Held already.
	Held(track::Resolving, u64, group::Consumer),
	/// One group fetched whole, as a fill joining the current group reads it.
	Whole {
		info: track::Resolving,
		key: u64,
		fetching: kio::Pending<track::Fetching>,
		compression: bool,
	},
	/// Asking the serving copy for the range newest first, keeping the newest group it
	/// gives, which starts as the newest one held.
	Opening {
		open: track::Subscribing,
		range: FetchRange,
		compression: bool,
		best: Option<(u64, group::Consumer)>,
	},
	Reading {
		reader: crate::util::SendBox<track::Subscriber>,
		range: FetchRange,
		compression: bool,
		best: Option<(u64, group::Consumer)>,
		/// The best group parked past every frame, so its paced ingest runs on while a
		/// newer group behind it on the same stream is awaited.
		past: Option<group::Consumer>,
	},
}

impl FindLast {
	fn new(
		track: &track::Consumer,
		range: FetchRange,
		priority: i8,
		compression: bool,
		ahead: Option<Ahead>,
	) -> Result<Self, Error> {
		let (start, end) = (range.start.group, range.end.group);
		if start == end {
			return Ok(Self::Single(FindFetch::new(
				track,
				start,
				range.start.object,
				priority,
				compression,
				ahead,
			)));
		}
		if start > end {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let held = |key: u64| {
			track
				.peek_group(key)
				.filter(|group| group.first_frame() == 0)
				.map(|group| match compression {
					true => group.compressed(),
					false => group,
				})
		};
		// The newest group held, once every key past it through the end is proven never
		// produced. Only the newest is judged: an older one has that group past it.
		let newest = track
			.cached_groups(start..end + 1)
			.last()
			.and_then(|key| Some((*key, held(*key)?)));
		if let Some((key, group)) = &newest
			&& tail_skipped(track, key + 1, end)
		{
			return Ok(Self::Held(track.info().into_inner(), *key, group.clone()));
		}
		if !track.has_range_source() {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		// Only keys past the newest group held can hold a newer one.
		let from = newest.as_ref().map_or(start, |(key, _)| key + 1);
		let subscription = track::Subscription {
			history: true,
			placed: [(0, from)].into(),
			ranges: vec![track::Range {
				start: track::Start::Time(from),
				end: Some(end),
				priority,
				order: Order::Descending,
			}],
			..Default::default()
		};
		Ok(Self::Opening {
			open: track.subscribe(subscription).into_inner(),
			range,
			compression,
			best: newest,
		})
	}

	/// Group `key` alone, fetched whole.
	fn whole(track: &track::Consumer, key: u64, priority: i8, compression: bool) -> Self {
		Self::Whole {
			info: track.info().into_inner(),
			key,
			fetching: track.fetch_group(
				key,
				group::Fetch {
					priority,
					..Default::default()
				},
			),
			compression,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		track: &track::Consumer,
	) -> Poll<Result<(track::Info, u64, group::Consumer), Error>> {
		loop {
			match self {
				Self::Whole {
					info,
					key,
					fetching,
					compression,
				} => {
					let group = ready!(kio::Task::poll(&mut **fetching, waiter))?;
					let group = match compression {
						true => group.compressed(),
						false => group,
					};
					return Poll::Ready(Ok((ready!(info.poll_ok(waiter))?, *key, group)));
				}
				Self::Single(find) => {
					let (info, group) = ready!(find.poll(waiter, track))?;
					return Poll::Ready(Ok((info, find.key, group)));
				}
				Self::Held(info, key, group) => {
					return Poll::Ready(Ok((ready!(info.poll_ok(waiter))?, *key, group.clone())));
				}
				Self::Opening {
					open,
					range,
					compression,
					best,
				} => {
					let reader = ready!(open.poll_ok(waiter))?;
					let best = best.take();
					*self = Self::Reading {
						reader: crate::util::SendBox::new(reader),
						range: *range,
						compression: *compression,
						past: best.as_ref().map(|(_, group)| group.clone().with_range(u64::MAX..)),
						best,
					};
				}
				Self::Reading {
					reader,
					range,
					compression,
					best,
					past,
				} => {
					// Groups arrive in any order: the newest one given is the range's last once
					// the keys past it are proven never produced, which the read ending settles.
					let ended = loop {
						if let Some(past) = past {
							let _ = past.poll_next_frame(waiter);
						}
						match ready!(reader.poll_recv_group(waiter))? {
							Some(group) => {
								let key = group.start;
								if (range.start.group..=range.end.group).contains(&key)
									&& best.as_ref().is_none_or(|(newest, _)| key > *newest)
								{
									*past = Some(group.clone().with_range(u64::MAX..));
									*best = Some((key, group));
								}
								if best
									.as_ref()
									.is_some_and(|(key, _)| tail_skipped(track, key + 1, range.end.group))
								{
									break false;
								}
							}
							None => break true,
						}
					};
					let (key, group) = match best.take() {
						Some((key, group)) if !ended || tail_skipped(track, key + 1, range.end.group) => (key, group),
						_ => return Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
					};
					let group = match compression {
						true => group.compressed(),
						false => group,
					};
					return Poll::Ready(Ok((reader.info().clone(), key, group)));
				}
			}
		}
	}
}

/// Whether the keys from `next` through `end` were never produced: the track ended at
/// `next`, or a declared skip run through `end` reaches back over them.
fn tail_skipped(track: &track::Consumer, next: u64, end: u64) -> bool {
	next > end
		|| track.final_key().is_some_and(|last| last <= next)
		|| end
			.checked_add(1)
			.is_some_and(|after| after - next <= track.skipped_below(after))
}

/// What a range does about a group that neither the cache nor any source can serve.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
	/// Refuse the range: a FETCH answers with an error the requester can act on.
	Refuse,
	/// Serve the rest, with the group marked unknown on the stream: a subscription's fill has
	/// no answer to refuse with, and its live cursor already passed the groups it covers.
	Mark,
}

/// Where a range FETCH's groups below its last come from. Each is read only once the stream
/// wrote the one before it, so a FETCH holds one group at a time however wide its range.
enum RangeSource {
	/// The cache held every group of the range when it was answered, or nothing can fill the
	/// ones it misses, each peeked as the stream reaches it: an idle copy's history read
	/// waits on a resume this does not need.
	Cached {
		track: track::Consumer,
		compression: bool,
	},
	/// A history read asking the serving copy for the groups it misses.
	Opening(track::Subscribing, bool),
	Reading(crate::util::SendBox<track::Ordered>, bool),
}

impl RangeSource {
	/// The source of the groups in `groups`, or `None` when there are none to read. A copy
	/// with no source to fill a miss from answers a range it does not hold whole as `missing`
	/// says.
	fn new(
		track: &track::Consumer,
		groups: std::ops::Range<u64>,
		priority: i8,
		compression: bool,
		missing: Missing,
	) -> Result<Option<Self>, Error> {
		if groups.is_empty() {
			return Ok(None);
		}
		let mut next = groups.start;
		let mut whole = true;
		for key in track.cached_groups(groups.clone()) {
			if key - next > track.skipped_below(key)
				|| track.peek_group(key).is_none_or(|group| group.first_frame() != 0)
			{
				whole = false;
				break;
			}
			next = key + 1;
		}
		whole &= groups.end - next <= track.skipped_below(groups.end);
		let sourced = track.has_range_source();
		if whole || (!sourced && missing == Missing::Mark) {
			return Ok(Some(Self::Cached {
				track: track.clone(),
				compression,
			}));
		}
		if !sourced {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let subscription = track::Subscription {
			history: true,
			placed: [(0, groups.start)].into(),
			ranges: vec![track::Range {
				start: track::Start::Time(groups.start),
				end: Some(groups.end - 1),
				priority,
				order: Order::Ascending,
			}],
			..Default::default()
		};
		Ok(Some(Self::Opening(
			track.subscribe(subscription).into_inner(),
			compression,
		)))
	}

	/// The next group from `next` below `end`, or `None` once there is none.
	fn poll_next(
		&mut self,
		waiter: &kio::Waiter,
		next: u64,
		end: u64,
	) -> Poll<Result<Option<(u64, group::Consumer)>, Error>> {
		loop {
			let (key, group, compression) = match self {
				Self::Cached { track, compression } => {
					// One evicted since is left out, for the stream to mark unknown.
					let mut from = next;
					let found = loop {
						let Some(key) = track.key_from(from).filter(|key| *key < end) else {
							break None;
						};
						match track.peek_group(key).filter(|group| group.first_frame() == 0) {
							Some(group) => break Some((key, group)),
							None => from = key + 1,
						}
					};
					let Some((key, group)) = found else {
						return Poll::Ready(Ok(None));
					};
					(key, group, *compression)
				}
				Self::Opening(open, compression) => {
					let reader = ready!(open.poll_ok(waiter))?.ordered();
					*self = Self::Reading(crate::util::SendBox::new(reader), *compression);
					continue;
				}
				Self::Reading(reader, compression) => {
					let Some(group) = ready!(reader.poll_next_group(waiter))? else {
						return Poll::Ready(Ok(None));
					};
					let key = group.start;
					if key < next {
						continue;
					}
					if key >= end {
						return Poll::Ready(Ok(None));
					}
					(key, group, *compression)
				}
			};
			let group = match compression {
				true => group.compressed(),
				false => group,
			};
			return Poll::Ready(Ok(Some((key, group))));
		}
	}
}

/// A broadcast whose route table is watched for changes in what we advertise: the
/// namespace becoming (un)advertisable, or its path or cost moving.
struct Watched {
	/// The route last announced for this namespace, as the origin delivered it.
	route: crate::origin::RouteInfo,
	/// The advertisement last buffered for this namespace, or [`Advert::None`] while
	/// filtered. A different selection needs another message once this one is answered.
	sent: Advert,
	/// The peer should hold this namespace but does not: it refused the request, or we
	/// could not get a stream to make it on. Nothing about that clears on its own, so the
	/// loop comes back to it on a timer.
	deferred: bool,
	/// What the peer's refusal said about coming back, which outranks that timer.
	refused: Refused,
	/// How long to stay away the next time the peer ends this advertisement while idle.
	lapse: Duration,
	/// How long to stay away the next time the peer refuses this namespace with a retry
	/// interval of 0.
	reoffer: Duration,
}

/// What a refusal said about re-offering the namespace.
///
/// A peer answers a request it declines with a retry interval ({{moqt}} REQUEST_ERROR),
/// and ignoring it is how a permanent refusal (unauthorized, uninterested) turns into a
/// request every few seconds for the life of the session. An interval of 0 asks not to be
/// offered the namespace again, but a peer has nothing else to say when it only cannot take
/// it now, so that one reads as a long wait of our own rather than forever
/// ([`Watched::declined`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Refused {
	/// Never refused, or refused on a draft whose error carries no interval, so our own
	/// backoff is the only guidance there is.
	#[default]
	No,
	/// Refused with a minimum wait before re-offering.
	Until(crate::clock::Instant),
	/// Refused with an interval past the clock's range: there is no coming back to wait for.
	Never,
}

impl Refused {
	/// Whether a fresh offer may go out now.
	///
	/// The single gate, consulted on every reconciliation rather than only on the retry
	/// sweep: a route change re-prices an advertisement but does not excuse us from a
	/// wait the peer asked for, nor make a refused namespace a different one.
	fn offerable(&self, now: crate::clock::Instant) -> bool {
		match self {
			Self::No => true,
			Self::Until(at) => now >= *at,
			Self::Never => false,
		}
	}

	/// When a fresh offer may go out, or `None` if never.
	fn offerable_at(&self, now: crate::clock::Instant) -> Option<crate::clock::Instant> {
		match self {
			Self::No => Some(now),
			Self::Until(at) => Some(*at),
			Self::Never => None,
		}
	}

	/// Whether the loop should keep coming back at all. Only a refusal past the clock's
	/// range ends it; a wait still has to arm the timer that counts it out.
	fn pending(&self) -> bool {
		*self != Self::Never
	}
}

impl Watched {
	fn new(route: crate::origin::RouteInfo) -> Self {
		Self {
			route,
			sent: Advert::None,
			deferred: false,
			refused: Refused::No,
			lapse: RETRY_BASE,
			reoffer: REOFFER_BASE,
		}
	}

	/// The peer ended an advertisement it had accepted. The wait doubles each time, so a
	/// peer that ends every one it accepts sees them on a backoff rather than in a loop.
	fn lapsed(&mut self, now: crate::clock::Instant) -> Refused {
		let wait = self.lapse;
		self.lapse = (wait * 2).min(RETRY_MAX);
		Refused::Until(now.saturating_add(wait))
	}

	/// The peer refused the namespace, naming a retry interval in milliseconds.
	///
	/// 0 asks not to be offered it again. That is also all a relay can say when another
	/// session still holds the name, as the old one does for a moment when a publisher moves
	/// between sessions, and it sends nothing when the name frees up. Read as forever, the
	/// name is then published by nobody for the rest of the session. So the offer comes
	/// back, on a wait that doubles up to [`REOFFER_MAX`]: a peer that could not take the
	/// name yet is asked again soon, one that never wants it once a minute. An interval past
	/// the clock's range has no coming back.
	fn declined(&mut self, retry_interval: u64, now: crate::clock::Instant) -> Refused {
		match retry_interval {
			0 => {
				let wait = self.reoffer;
				self.reoffer = (wait * 2).min(REOFFER_MAX);
				Refused::Until(now.saturating_add(wait))
			}
			ms => now
				.checked_add(Duration::from_millis(ms))
				.map_or(Refused::Never, Refused::Until),
		}
	}
}

/// What to advertise to this peer for one broadcast.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Advert {
	/// Nothing: every route loops through the peer or us, or none is announced.
	#[default]
	None,
	/// The namespace, with its hop path and accumulated cost when MoQ Cluster is negotiated.
	Some(ietf::AdvertParams),
}

impl Advert {
	/// Whether the peer should hold this namespace at all.
	fn wanted(&self) -> bool {
		!matches!(self, Self::None)
	}

	/// Whether replacing `held` with this would change the original publisher, the first
	/// HOP_PATH entry. moq-cluster-01 receivers close the session over an update that does,
	/// so the namespace is withdrawn and advertised again instead.
	fn reroots(&self, held: &Self) -> bool {
		let first = |advert: &Self| match advert {
			Self::Some(ietf::AdvertParams { cluster: Some(cluster) }) => cluster.hops.hops().iter().next().copied(),
			_ => None,
		};
		matches!((first(self), first(held)), (Some(next), Some(held)) if next != held)
	}

	/// The parameters to put on the wire, as the message structs carry them.
	fn params(&self) -> ietf::AdvertParams {
		match self {
			Self::Some(params) => params.clone(),
			Self::None => Default::default(),
		}
	}
}

/// How long to wait for a stream to advertise one namespace on.
///
/// Only reached when the peer has granted no more, which on this path means it is holding
/// every advertisement we already sent. Long enough that a merely slow peer is not given
/// up on, short enough that the loop resumes and can retire something.
const ADVERTISE_TIMEOUT: Duration = Duration::from_secs(5);

/// First wait before re-offering a namespace we could not get up.
const RETRY_BASE: Duration = Duration::from_millis(100);

/// Ceiling on that wait. The loop retries for the life of the session, so it must settle
/// into a slow poll rather than a spin.
const RETRY_MAX: Duration = Duration::from_secs(5);

/// First wait before offering again a namespace the peer refused with a retry interval of 0.
/// The peer asked not to be asked, so this is far slower than [`RETRY_BASE`], yet short
/// enough that a name another session was letting go of is taken up within the handover.
const REOFFER_BASE: Duration = Duration::from_secs(5);

/// Ceiling on that wait: a peer that never wants the namespace hears of it once a minute.
const REOFFER_MAX: Duration = Duration::from_secs(60);

/// Spread a retry over half its window, so every namespace on a busy relay does not come
/// back at the same instant.
fn jitter(delay: Duration) -> Duration {
	use rand::RngExt;
	delay.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0)
}

/// Where one announce loop's advertisements go.
enum Target {
	/// Inline NAMESPACE entries on the SUBSCRIBE_NAMESPACE stream that asked for them.
	// Boxed, so the request-per-advertisement loop doesn't carry a stream's worth of padding.
	Inline(Box<Stream<Transport, Version>>),
	/// Each advertisement on its own unsolicited PUBLISH_NAMESPACE request.
	Requests,
}

impl Target {
	/// The SUBSCRIBE_NAMESPACE stream this loop answers, if any.
	fn stream(&mut self) -> Option<&mut Stream<Transport, Version>> {
		match self {
			Self::Inline(stream) => Some(stream.as_mut()),
			Self::Requests => None,
		}
	}

	fn poll_event(&mut self, finished: &mut bool, version: Version, waiter: &kio::Waiter) -> Poll<NamespaceEvent> {
		use super::request_stream::{NamespaceUpdate, Next};

		let Some(stream) = self.stream() else {
			return Poll::Pending;
		};
		// A peer may send any number of GOAWAYs, so skipping them must not hold the task.
		let mut budget = kio::coop::Budget::new(32);
		while !*finished {
			match stream.reader.poll_decode_maybe::<Next<NamespaceUpdate>>(waiter) {
				Poll::Ready(Ok(Some(Next::Message(update)))) => return Poll::Ready(NamespaceEvent::Request(update)),
				// A yield still falls through to the writer's terminal check below.
				Poll::Ready(Ok(Some(Next::GoAway))) if budget.poll_yield(waiter).is_pending() => break,
				Poll::Ready(Ok(Some(Next::GoAway))) => {}
				Poll::Ready(Ok(None)) if !super::request_stream::fin_cancels(version) => *finished = true,
				Poll::Ready(Ok(None)) => return Poll::Ready(NamespaceEvent::Closed(Ok(()))),
				Poll::Ready(Err(err)) => return Poll::Ready(NamespaceEvent::Closed(Err(err))),
				Poll::Pending => break,
			}
		}
		stream.writer.poll_closed(waiter).map(NamespaceEvent::Closed)
	}
}

/// One announce loop's state: where its advertisements go, and what the peer holds.
struct Namespaces {
	/// What the peer declared in its SETUP, which decides what an advertisement carries.
	peer: cluster::Peer,
	target: Target,
	/// Every announced broadcast under this loop's prefix.
	watched: HashMap<crate::Path, Watched>,
	/// The open PUBLISH_NAMESPACE request carrying each advertised namespace. Empty when
	/// the entries ride a SUBSCRIBE_NAMESPACE stream inline.
	requests: HashMap<crate::Path, NamespaceRequest>,
	/// Requests with an update to send, in the order they asked for a request ID. Each
	/// waits for credit beside the loop's other work and computes its update when it gets
	/// one, so a later change supersedes an earlier one that is still waiting.
	updates: VecDeque<crate::Path>,
	/// Advertisements and updates in flight, each answered on its own stream, by when each
	/// gives up. Sent in order with one timeout, so the front is the earliest; an entry
	/// whose request moved on is skipped when it reaches the front.
	inflight: VecDeque<(crate::clock::Instant, crate::Path)>,
	/// Requests whose stream woke the loop, so a wake polls those rather than every
	/// update in flight.
	woken: Arc<Woken>,
	/// What we may advertise: our grant and the ceiling on the peer.
	permit: crate::auth::Permit,
	/// The dispatcher-owned gate for a solicited namespace request.
	gate: Option<crate::auth::Gate>,
	/// The auth epoch last applied to `permit`.
	epoch: u64,
	/// Whether this discovery cursor includes hidden namespaces.
	hidden: bool,
}

impl Namespaces {
	fn new(peer: cluster::Peer, target: Target) -> Self {
		Self {
			peer,
			target,
			watched: HashMap::new(),
			requests: HashMap::new(),
			updates: VecDeque::new(),
			inflight: VecDeque::new(),
			woken: Default::default(),
			permit: Default::default(),
			gate: None,
			epoch: 0,
			hidden: false,
		}
	}

	/// What the peer negotiated for an advertisement's parameters.
	fn negotiated(&self) -> ietf::Negotiated {
		ietf::Negotiated {
			cluster: self.peer.negotiated(),
		}
	}

	/// Whether we may advertise `path`. An unknown grant allows everything.
	fn permitted(&self, path: &crate::Path) -> bool {
		self.permit.matches(path.as_str())
	}
}

/// How a subscription's serve loop ended, short of the peer cancelling it.
#[derive(Debug)]
enum Served {
	/// The track and any fill finished, or serving ended with this error.
	Track(Result<(), Error>),
	/// An update could not be applied, its parameters unsupported (draft-18 section 10.9.1).
	/// The update was already answered, and PUBLISH_DONE says UPDATE_FAILED.
	UpdateFailed(Error),
	/// FORWARD=0 paused the subscription, which stays established. True when an update set
	/// it and is not answered yet, false when a SUBSCRIBE started paused.
	Paused(bool),
}

/// What reading a subscriber's next message on its request stream found.
enum UpdateRead {
	/// A REQUEST_UPDATE, already decoded.
	Update(super::request_stream::Update),
	/// The subscriber cancelled.
	Cancelled,
	/// Reading failed, such as on a malformed message or a Request ID we never granted. A
	/// protocol violation already closed the session.
	Failed(Error),
}

/// How an admitted subscription came out of serving.
enum Subscribed {
	/// It never started, refused with this reason and error before SUBSCRIBE_OK, and the
	/// Retry Interval an upstream refusal asked for.
	Refused(String, Error, Option<Duration>),
	/// The subscriber withdrew it, or the session closed, before SUBSCRIBE_OK.
	Withdrawn,
	/// It was served, and opened this many group streams.
	Served(Served, u64),
}

impl Served {
	/// The PUBLISH_DONE status and reason this end reports on `version`.
	fn status(&self, version: Version) -> (ietf::PublishDoneStatus, &'static str) {
		match self {
			Self::Track(Ok(())) => (ietf::PublishDoneStatus::TrackEnded, "track ended"),
			Self::Track(Err(
				Error::Session(crate::SessionError::Unauthorized) | Error::Stream(StreamError::Unauthorized),
			)) => (ietf::PublishDoneStatus::Unauthorized, "not granted"),
			// Draft-23 registers EXPIRED_AUTH_TOKEN for this. Before it PUBLISH_DONE registers
			// no token expiry, and its EXPIRED means the subscription's own lifetime ran out,
			// so an expired token is reported as no longer granted.
			Self::Track(Err(err)) if super::error::token_expired(err) => {
				(ietf::PublishDoneStatus::token_expired(version), "token expired")
			}
			// The code its group streams reset with, so a relay passes a malformed upstream on
			// rather than hiding it behind INTERNAL_ERROR.
			Self::Track(Err(err)) if crate::StreamError::from(err) == crate::StreamError::MalformedTrack => {
				(ietf::PublishDoneStatus::MalformedTrack, "malformed track")
			}
			Self::Track(Err(_)) => (ietf::PublishDoneStatus::InternalError, "internal error"),
			Self::UpdateFailed(_) => (ietf::PublishDoneStatus::UpdateFailed, "update failed"),
			// Pausing ends no subscription, so nothing reports it.
			Self::Paused(_) => (ietf::PublishDoneStatus::InternalError, "paused"),
		}
	}
}

/// What woke an announce-forwarding loop.
enum NamespaceEvent {
	/// The session or stream ended, with the result to surface.
	Closed(Result<(), Error>),
	/// A requester changes the namespace prefix.
	Request(super::request_stream::NamespaceUpdate),
	/// An origin-level route (un)announce: whether it is active and whether it
	/// restarts, `None` once the announce stream ends.
	Update(Option<(crate::announce::Announce, bool, bool)>),
	/// The retry sleep fired: re-offer whatever the peer should be holding and isn't.
	Retry,
	/// Our grant or the ceiling changed: re-check every namespace against it.
	Regrant(crate::auth::Permit),
	/// The queued update at the front got this request ID.
	Renew(RequestId),
	/// What came back for an advertisement or update in flight.
	Answered(crate::Path, Result<Answer, Error>),
}

/// What came back for a PUBLISH_NAMESPACE or an update in flight.
enum Answer {
	/// The peer's REQUEST_OK or REQUEST_ERROR.
	Message(super::request_stream::Framed),
	/// The peer ended the request instead, which cancels it.
	Ended,
	/// Nothing before its deadline.
	Late,
}

/// The requests whose stream woke an announce loop since it last looked.
#[derive(Default)]
struct Woken {
	suffixes: std::sync::Mutex<Vec<crate::Path>>,
	/// The loop, woken in turn.
	owner: std::sync::Mutex<Option<std::task::Waker>>,
}

impl Woken {
	/// A waker that marks `suffix` woken.
	fn waker(self: &Arc<Self>, suffix: crate::Path) -> std::task::Waker {
		std::task::Waker::from(Arc::new(RequestWaker {
			woken: self.clone(),
			suffix,
		}))
	}
}

struct RequestWaker {
	woken: Arc<Woken>,
	suffix: crate::Path,
}

impl std::task::Wake for RequestWaker {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref()
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.woken.suffixes.lock().unwrap().push(self.suffix.clone());
		if let Some(owner) = &*self.woken.owner.lock().unwrap() {
			owner.wake_by_ref();
		}
	}
}

#[derive(Clone)]
pub(super) struct Publisher {
	pub(super) withdrawal: crate::session::Withdrawal,
	// Arms the advertise, retry, and linger timers.
	runtime: crate::clock::Deadlines,
	session: Transport,
	// Traffic stats are attributed through this tagged origin handle.
	origin: origin::Consumer,
	pub(super) control: Control,
	// Our own Hop ID, stamped onto every advertisement we forward. Taken from the
	// origin we consume so it matches the local relay identity across every session,
	// which is what makes cross-session loop detection work.
	self_origin: crate::Hop,
	// The identity assigned to the peer (a fresh per-session id, or one the caller
	// pinned with `with_peer_node`), used when the peer declares
	// none itself. A peer that negotiates the MoQ Cluster extension declares its own,
	// which wins unless it withheld it as the reserved 0.
	peer_node: crate::NodeId,
	// What the peer declared in its SETUP, filled when that stream is read.
	peer_setup: peer::PeerSetup,
	// Shared across request handlers; None marks a dispatched subscription still resolving.
	joins: kio::Shared<HashMap<RequestId, Option<Joined<GroupOf<Transport>>>>>,
	version: Version,
	// Our grant: only what it lets us publish is advertised and served, and a
	// shrink withdraws what it no longer covers.
	auth: crate::auth::Link,
	// Dispatched finite serves, including those not yet polled.
	pub(super) owed: Arc<AtomicUsize>,
	// Subscriptions the peer holds, PUBLISHes for its listings included, counted for the peak.
	pub(super) subscriptions: crate::session::Slots,
	// Ranks every subscription's group streams against each other for the transport.
	priority: PriorityQueue,
}

/// Authorization selected by dispatch: a standalone path or a live parent subscription.
enum FetchGate {
	Standalone(origin::Admission),
	Joining { id: RequestId, auth: crate::auth::Link },
}

/// A dispatched SUBSCRIBE or FETCH serve, counted until dropped.
struct Serve {
	owed: Arc<AtomicUsize>,
	_working: crate::session::Working,
}

impl Drop for Serve {
	fn drop(&mut self) {
		self.owed.fetch_sub(1, Ordering::Relaxed);
	}
}

/// The snapshot a joining FETCH inherits from its subscription.
#[derive(Clone)]
#[expect(
	clippy::large_enum_variant,
	reason = "one per live subscription, and the small variants refuse at once; an allow, since the size gap varies by feature set"
)]
enum Joined<G> {
	/// This subscription's filter is not supported by the joining FETCH handler.
	Unsupported,
	/// No objects existed when the subscription started.
	Empty,
	/// The prefix ending immediately after the saved Largest Object.
	Group {
		end: Location,
		cache: track::Consumer,
		/// Keep the advertised head readable even if the producer drops before PUBLISH_DONE.
		head: Option<group::Consumer>,
		/// The subscription's original selection, including its source grant.
		namespace: crate::auth::Publication,
		/// The subscription's ranking, which the fetch joins.
		ranking: Ranking<G>,
	},
}

/// One subscription's entry in [`Publisher::joins`], removed when the subscription ends, or
/// for a track that ended cleanly, once its [`Retain`] lets go.
///
/// A fetch that arrives afterwards then finds nothing and is refused, rather than being
/// answered from a group that is no longer the edge of anything.
struct Join<G> {
	joins: kio::Shared<HashMap<RequestId, Option<Joined<G>>>>,
	request_id: RequestId,
}

impl<G> Join<G> {
	/// Whether a joining FETCH would be answered from this entry rather than refused.
	fn answers(&self) -> bool {
		matches!(
			self.joins.read().get(&self.request_id),
			Some(Some(Joined::Group { .. }))
		)
	}
}

/// A cleanly finished draft-18 subscription's join, kept past PUBLISH_DONE.
///
/// The subscriber sends its joining FETCH once SUBSCRIBE_OK arrives, so on a track that ends
/// within about an RTT of it the FETCH reaches us after PUBLISH_DONE, and would lose the
/// Largest group's head. The entry holds the track's cache, which a peer controls, so it is
/// bounded by the request: kept until the subscriber closes its side (ours holds it open until
/// the FETCH's head lands or its settle grace ends), and no longer than what authorized the
/// subscription, since a late FETCH reads the cache on that authority. The open request still takes its stream
/// credit and subscription slot meanwhile.
struct Retain {
	_join: Join<GroupOf<Transport>>,
	gate: crate::auth::Gate,
	_slot: crate::auth::Hold,
}

impl Retain {
	/// Ready once what authorized the subscription no longer covers it.
	fn poll_lapsed(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.gate.poll_denied(waiter)
	}
}

impl<G> Drop for Join<G> {
	fn drop(&mut self) {
		self.joins.lock().remove(&self.request_id);
	}
}

/// Serves a SUBSCRIBE on its bidi stream, from the checks on its first poll to the last
/// message the request carries.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
enum SubscribeServe {
	/// The request holds its stream: from its checks to the subscription's end.
	Open {
		request: SubscribeRequest,
		state: SubscribeState,
	},
	/// Deliver a buffered REQUEST_ERROR without holding the selection or join.
	Refuse(super::request_stream::Reject),
	/// A withdrawn request keeps its stream credit until verification stops.
	Release {
		publisher: Publisher,
		credit: kio::Producer<()>,
		_stream: Stream<Transport, Version>,
	},
	/// Ending the subscription with PUBLISH_DONE, which closes the request.
	PublishDone {
		publisher: Publisher,
		credit: kio::Producer<()>,
		done: WritePublishDone,
	},
	Done,
}

/// What a SUBSCRIBE holds whichever step it is at, until PUBLISH_DONE takes its stream.
struct SubscribeRequest {
	publisher: Publisher,
	stream: Stream<Transport, Version>,
	/// Its serving parameters follow the updates applied while paused.
	msg: ietf::Subscribe<'static>,
	gate: origin::Admission,
	/// Registered at dispatch, before either request task can be polled.
	join: Option<Join<GroupOf<Transport>>>,
	/// Held for the life of the subscription, and by the verification of a token it waits
	/// on, even past a cancel. The request keeps its stream, and so its stream credit or
	/// request window slot, until both let go, so a peer cancelling and resubscribing cannot
	/// leave more verifications in flight than its credit admits.
	credit: kio::Producer<()>,
	request_finished: bool,
	messages: super::request_stream::Messages,
	/// The group stream count once SUBSCRIBE_OK is buffered, which decides how a request
	/// whose authority ends is told.
	acked: Option<Arc<AtomicU64>>,
	/// Set once the track ran to its end, which is all that leaves a join worth keeping.
	track_ended: bool,
}

/// A cleanly finished subscription's join, with the subscription slot it keeps holding
/// past PUBLISH_DONE; see [`Retain`].
type Kept = (Join<GroupOf<Transport>>, crate::auth::Hold);

/// How a subscription ends with PUBLISH_DONE: what `served` reports, after `streams` group
/// streams, keeping the join when `kept`.
struct Finished {
	served: Served,
	streams: u64,
	kept: Option<Kept>,
}

/// Where a step of an open SUBSCRIBE leaves it.
enum Next {
	Step(SubscribeState),
	End(SubscribeEnd),
}

enum SubscribeEnd {
	Refuse,
	Release,
	PublishDone(Finished),
}

enum SubscribeState {
	/// Not polled yet: the request's checks run on its first poll.
	Start,
	/// Verifying the request's AUTHORIZATION TOKEN, a session token whose grant joins the
	/// scope, holding the subscription's slot with the credit.
	Verify {
		verdict: crate::auth::RequestVerdict,
		slot: crate::auth::Hold,
	},
	Select {
		slot: crate::auth::Hold,
		verified: Option<Result<crate::auth::Grant, crate::auth::Refusal>>,
	},
	/// Admitted, serving under its authority.
	Serve {
		serving: Box<Serving>,
		slot: crate::auth::Hold,
	},
	/// Over, or between two steps.
	Done,
}

impl SubscribeServe {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, SubscribeServe::Done) {
				SubscribeServe::Open { mut request, mut state } => match request.poll(waiter, &mut state) {
					Poll::Ready(Ok(SubscribeEnd::PublishDone(finished))) => {
						tracing::debug!(id = %request.msg.request_id, streams = finished.streams, "subscribe finished");
						request.publish_done(finished)
					}
					Poll::Ready(Ok(SubscribeEnd::Refuse)) => {
						tracing::debug!(id = %request.msg.request_id, "subscribe refused");
						SubscribeServe::Refuse(super::request_stream::Reject::buffered(request.stream, Ok(())))
					}
					Poll::Ready(Ok(SubscribeEnd::Release)) => {
						tracing::debug!(id = %request.msg.request_id, "subscribe withdrawn");
						SubscribeServe::Release {
							publisher: request.publisher,
							credit: request.credit,
							_stream: request.stream,
						}
					}
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = SubscribeServe::Open { request, state };
						return Poll::Pending;
					}
				},
				SubscribeServe::Refuse(mut reject) => {
					let res = reject.poll(waiter);
					if res.is_pending() {
						*self = SubscribeServe::Refuse(reject);
					}
					return res;
				}
				SubscribeServe::Release {
					publisher,
					credit,
					_stream,
				} => {
					if publisher.poll_released(waiter, &credit).is_pending() {
						*self = SubscribeServe::Release {
							publisher,
							credit,
							_stream,
						};
						return Poll::Pending;
					}
					return Poll::Ready(Ok(()));
				}
				SubscribeServe::PublishDone {
					publisher,
					credit,
					mut done,
				} => {
					let res = done.poll(waiter, &publisher, &credit);
					if res.is_pending() {
						*self = SubscribeServe::PublishDone {
							publisher,
							credit,
							done,
						};
					}
					return res;
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				SubscribeServe::Done => panic!("polled after it resolved"),
			};
		}
	}
}

impl SubscribeRequest {
	/// Stop holding the admission as soon as only stream teardown remains.
	fn poll(&mut self, waiter: &kio::Waiter, state: &mut SubscribeState) -> Poll<Result<SubscribeEnd, Error>> {
		loop {
			let next = match state {
				SubscribeState::Start => self.start()?,
				SubscribeState::Verify { verdict, .. } => {
					let fin_cancels = super::request_stream::fin_cancels(self.publisher.version);
					// The subscriber cancelling or the session closing withdraws the token.
					let verified = ready!(self.publisher.poll_until_withdrawn(
						&mut self.stream,
						fin_cancels,
						waiter,
						|waiter| verdict.poll_grant(waiter)
					));
					let SubscribeState::Verify { verdict, slot } = std::mem::replace(state, SubscribeState::Done)
					else {
						unreachable!("matched above");
					};
					drop(verdict);
					let Some(verified) = verified else {
						return Poll::Ready(Ok(SubscribeEnd::Release));
					};
					Next::Step(SubscribeState::Select {
						slot,
						verified: Some(verified),
					})
				}
				SubscribeState::Select { .. } => {
					let selected = ready!(self.publisher.poll_until_withdrawn(
						&mut self.stream,
						super::request_stream::fin_cancels(self.publisher.version),
						waiter,
						|waiter| self.gate.poll_select(waiter),
					));
					let SubscribeState::Select { slot, verified } = std::mem::replace(state, SubscribeState::Done)
					else {
						unreachable!()
					};
					let Some(selected) = selected else {
						return Poll::Ready(Ok(SubscribeEnd::Release));
					};
					let allowed = selected
						.map_err(crate::auth::Refusal::from)
						.and_then(|()| match verified {
							Some(answer) => self.gate.auth.admit(answer),
							None if self.gate.auth.allows() => Ok(()),
							None => Err(Error::Stream(StreamError::Unauthorized).into()),
						});
					match allowed {
						Ok(()) => Next::Step(self.admitted(slot)),
						Err(refusal) => self.refuse(&refusal.error, &refusal.reason, None)?,
					}
				}
				SubscribeState::Serve { serving, .. } => {
					// Polled first, so the request never acts on authority that already ended.
					let subscribed = match self.poll_ended(waiter) {
						Poll::Ready(refusal) => Err(refusal),
						Poll::Pending => Ok(ready!(serving.poll(waiter, self))),
					};
					let SubscribeState::Serve { serving, slot } = std::mem::replace(state, SubscribeState::Done) else {
						unreachable!("matched above");
					};
					// Dropping the serve releases what it holds upstream; only then is the peer told.
					drop(serving);
					self.served(subscribed, slot)?
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				SubscribeState::Done => panic!("polled after it resolved"),
			};
			match next {
				Next::Step(next) => *state = next,
				Next::End(end) => return Poll::Ready(Ok(end)),
			}
		}
	}

	/// End the subscription with PUBLISH_DONE, which takes the request's stream.
	fn publish_done(self, finished: Finished) -> SubscribeServe {
		let Finished { served, streams, kept } = finished;
		let gate = self.gate.auth;
		let retain = kept.map(|(join, slot)| Retain {
			_join: join,
			gate,
			_slot: slot,
		});
		SubscribeServe::PublishDone {
			done: WritePublishDone::new(self.stream, self.publisher.version, served, streams, retain),
			publisher: self.publisher,
			credit: self.credit,
		}
	}
}

impl SubscribeRequest {
	/// Check the request before admitting it, refusing what it cannot have.
	fn start(&mut self) -> Result<Next, Error> {
		let publisher = &self.publisher;
		let msg = &self.msg;
		if let Some(error) = super::namespace::refusal(&msg.track_namespace, publisher.version) {
			self.stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
			return Ok(Next::End(SubscribeEnd::Refuse));
		}
		// Logged beside the root rather than joined, so a namespace too long under it is
		// refused by the lookup, on this request alone.
		tracing::debug!(id = %msg.request_id, broadcast = %self.broadcast(), track = %msg.track_name, "subscribe started");

		// Serve only what our grant lets us publish, and stop once it no
		// longer does. Checked before resolving, so a denied request never reaches the
		// origin. Our own authorization of the peer (the scope) admits a request without a
		// token. An AUTHORIZATION TOKEN on the request goes to the application to verify, and
		// its grant joins the scope for every request (MoQ request-token as a session
		// credential); it only adds to the scope, so a request the scope already covers goes on
		// while it verifies. What the peer granted us bounds what we send either way, and never
		// stands in for our authorization of it.
		let gate = &self.gate.auth;
		let token = match &msg.authorization_token {
			Some(token)
				if publisher
					.auth
					.within_grant(crate::auth::Direction::Publish, msg.track_namespace.as_str())
					&& gate.token_decides() =>
			{
				Some(token.0.clone())
			}
			_ => None,
		};
		if token.is_none() && !self.gate.pending() && !gate.allows() {
			return self.refuse(&Error::Stream(StreamError::Unauthorized), "not granted", None);
		}
		// Legal requests we can't honor are refused one at a time, never by closing the
		// session. Serving a Range Filter unfiltered would deliver objects the subscriber
		// excluded.
		if msg.range_filters {
			self.stream.writer.buffer_message(
				ietf::RequestError::ID,
				&ietf::RequestError {
					error_code: request::INVALID_FILTER,
					reason_phrase: "Range Filters exceed MAX_FILTER_RANGES=0".into(),
					retry_interval: 0,
				},
			)?;
			return Ok(Next::End(SubscribeEnd::Refuse));
		}
		let slot: crate::auth::Hold = Arc::new((publisher.subscriptions.hold(), self.credit.consume()));
		// Every subscription is gated so it ends once what the peer granted us stops covering
		// it, or the scope does.
		Ok(
			match token.and_then(|token| gate.present(token, Some(slot.clone()), self.gate.pending())) {
				Some(verdict) => Next::Step(SubscribeState::Verify { verdict, slot }),
				None if self.gate.pending() => Next::Step(SubscribeState::Select { slot, verified: None }),
				None if gate.allows() => Next::Step(self.admitted(slot)),
				None => self.refuse(&Error::Stream(StreamError::Unauthorized), "not granted", None)?,
			},
		)
	}

	/// The broadcast the request names, for its logs.
	fn broadcast(&self) -> crate::path::Rooted<'_> {
		crate::path::Rooted(self.publisher.origin.root(), &self.msg.track_namespace)
	}

	/// Serve the admitted request, which holds `slot` while it does.
	fn admitted(&mut self, slot: crate::auth::Hold) -> SubscribeState {
		SubscribeState::Serve {
			serving: Box::new(Serving::new(&self.publisher, &self.msg)),
			slot,
		}
	}

	/// Refuse the request with `err`, delivering its REQUEST_ERROR next, as
	/// [`subscribe_refusal`] words it.
	fn refuse(&mut self, err: &Error, reason: &str, retry: Option<Duration>) -> Result<Next, Error> {
		let error = subscribe_refusal(err, reason, self.publisher.version, retry);
		self.stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
		Ok(Next::End(SubscribeEnd::Refuse))
	}

	/// Ready once the subscription's authority ends: the gate on what the peer granted us and
	/// on the scope.
	fn poll_ended(&mut self, waiter: &kio::Waiter) -> Poll<crate::auth::Refusal> {
		if self.gate.auth.poll_denied(waiter).is_ready() {
			tracing::info!(broadcast = %self.broadcast(), track = %self.msg.track_name, "subscription no longer authorized");
			return Poll::Ready(Error::Stream(StreamError::Unauthorized).into());
		}
		Poll::Pending
	}

	/// How the request ends once serving stopped, or why its authority ended first. `slot`
	/// is the subscription's, which only a kept join holds on to.
	fn served(
		&mut self,
		subscribed: std::result::Result<Result<Subscribed, Error>, crate::auth::Refusal>,
		slot: crate::auth::Hold,
	) -> Result<Next, Error> {
		// A track that ended cleanly keeps what a joining FETCH needs (see [`Retain`]); any
		// other end drops the join, refusing a joining FETCH that has not answered yet.
		let kept = match (&subscribed, self.join.take()) {
			(Ok(Ok(Subscribed::Served(Served::Track(Ok(())), _))), Some(join))
				if self.track_ended && join.answers() =>
			{
				Some((join, slot))
			}
			_ => {
				// The subscription's demand is gone; only its credit may still wait on a
				// verification.
				drop(slot);
				None
			}
		};

		Ok(match subscribed {
			Ok(Ok(Subscribed::Served(served, streams))) => {
				Next::End(SubscribeEnd::PublishDone(Finished { served, streams, kept }))
			}
			Ok(Ok(Subscribed::Refused(reason, err, retry))) => self.refuse(track_failure(&err), &reason, retry)?,
			// Nobody is left to answer.
			Ok(Ok(Subscribed::Withdrawn)) => Next::End(SubscribeEnd::Release),
			Ok(Err(err)) => return Err(err),
			Err(refusal) => match &self.acked {
				Some(opened) => Next::End(SubscribeEnd::PublishDone(Finished {
					served: Served::Track(Err(refusal.error)),
					streams: opened.load(Ordering::Relaxed),
					kept,
				})),
				None => self.refuse(&refusal.error, &refusal.reason, None)?,
			},
		})
	}

	/// Mark the subscription for joining FETCHes from the boundary `serve` serves from, as its
	/// filter places it: the prefix ending right after `largest`, which `serve` then never
	/// serves itself. Older drafts save it on every resume, from the filter updates left.
	///
	/// The end is exclusive, and End Object 0 reads the whole group, which is that prefix
	/// when `largest` is the last Object ID a group can hold.
	fn save_join(&self, largest: Option<Location>, serve: &mut TrackServe) {
		let Some(join) = &self.join else {
			return;
		};
		let joined = match (serve.filter, largest) {
			(Filter::NextObject, Some(largest)) => {
				serve.joined = Some(largest);
				// A lookup by name can resolve to nothing once the producer drops.
				let cache = serve.track.serving_copy();
				Joined::Group {
					end: Location {
						group: largest.group,
						object: largest.object.checked_add(1).unwrap_or(0),
					},
					head: cache.peek_group(largest.group),
					cache,
					namespace: self.gate.auth.publication(),
					ranking: serve.ranking.clone(),
				}
			}
			(Filter::NextObject, None) => Joined::Empty,
			_ => Joined::Unsupported,
		};
		join.joins.lock().insert(self.msg.request_id, Some(joined));
	}
}

/// Why subscribing to a track failed, with the Retry Interval an upstream refusal asked for.
type Failed = track::Refusal;

/// An admitted SUBSCRIBE's serve, which ends however its authority does: dropping it
/// releases everything it holds upstream.
struct Serving {
	step: ServingStep,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one per subscription, boxed in its request; an allow, since the size gap varies by target"
)]
enum ServingStep {
	/// Resolving the broadcast.
	Resolve(Resolve),
	/// Broadcast resolved; each phase carries the handles valid in that phase.
	Resolved(Resolved),
	Done,
}

/// A resolved broadcast and the subscription lifecycle running against it.
struct Resolved {
	broadcast: crate::broadcast::Consumer,
	step: ResolvedStep,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one per subscription, boxed in its request; an allow, since the size gap varies by target"
)]
enum ResolvedStep {
	/// Subscribing to the track (initial SUBSCRIBE or resuming after pause).
	Subscribe {
		track: Result<track::Consumer, crate::broadcast::Unserved>,
		subscribe: SubscribeTrack,
		datagrams: Option<crate::datagram::Consumer>,
		/// Why subscribing to the track failed.
		stream_error: Option<Failed>,
		resuming: bool,
	},
	/// Waiting on the peer's SETUP for whether SUBSCRIBE_OK's properties may compress.
	Properties {
		track: TrackServe,
		/// A fill reads the group cache through its own consumer, independent of the
		/// subscription's cursor.
		cache: track::Consumer,
		edge: LiveEdge,
	},
	/// Flushing SUBSCRIBE_OK, then starting the fill it promised, if any.
	SubscribeOk { track: TrackServe, fill: Option<Fill> },
	/// Forwarding. A resumed subscription holds the track it resubscribed to.
	Forward {
		track: TrackServe,
		run: RunSubscription,
		_track: Option<track::Consumer>,
	},
	/// Flushing the REQUEST_OK answering the update that paused the subscription.
	Pausing,
	/// Paused, answering updates until one resumes it.
	Paused(WaitResume),
	/// Flushing the error that fails the resuming update.
	ResumeFailed(Error),
	/// Flushing the REQUEST_OK answering the resuming update.
	Resumed { track: TrackServe, cache: track::Consumer },
	/// Sending the END_OF_TRACK a subscription that ran to the track's end still owes:
	/// PUBLISH_DONE carries no end location, so the marker is what tells the subscriber
	/// where the track ended. One cancelled while the marker waits for stream credit
	/// abandons it.
	EndOfTrack {
		track: TrackServe,
		served: Served,
		marker: EndOfTrack,
	},
}

impl Serving {
	fn new(publisher: &Publisher, msg: &ietf::Subscribe<'_>) -> Self {
		let fin_cancels = super::request_stream::fin_cancels(publisher.version);
		Self {
			// We just received a subscribe for this exact namespace, so the peer must have
			// already seen the announcement. The immediate lookup resolves it at once, or
			// falls back to the route covering it (an `origin::Route`), if any.
			step: ServingStep::Resolve(Resolve::new(
				publisher.session.clone(),
				msg.track_namespace.clone(),
				fin_cancels,
			)),
		}
	}

	/// Stats (subscriptions, viewer refcount, groups/frames/bytes) are counted in the model,
	/// through the tagged `origin::Consumer` the broadcast resolves from.
	fn poll(&mut self, waiter: &kio::Waiter, request: &mut SubscribeRequest) -> Poll<Result<Subscribed, Error>> {
		// An upstream's refusal goes on with the Retry Interval it asked for, unless the
		// rendezvous answers in its place.
		let refused = |err: Error, rendezvous, resolved, retry| match rendezvous_error(&err, rendezvous, resolved) {
			Some(timeout) => Subscribed::Refused(err.to_string(), timeout, None),
			None => Subscribed::Refused(err.to_string(), err, retry),
		};
		let version = request.publisher.version;
		loop {
			let stream = &mut request.stream;
			match &mut self.step {
				ServingStep::Resolve(resolve) => {
					let broadcast =
						match ready!(resolve.poll(waiter, &request.publisher, stream, request.gate.selected())) {
							Ok(Some(broadcast)) => broadcast,
							// The reason is the origin's, not ours: a dynamic router refusing on
							// authorization or a drain says so, and only an unroutable path means the
							// broadcast is not here.
							Err(err) => return Poll::Ready(Ok(refused(err, request.msg.rendezvous, false, None))),
							Ok(None) => return Poll::Ready(Ok(Subscribed::Withdrawn)),
						};
					let datagrams = serving_datagrams(request, &broadcast);
					let track = broadcast.lookup(&request.msg.track_name, false);
					self.step = ServingStep::Resolved(Resolved {
						broadcast,
						step: ResolvedStep::Subscribe {
							track,
							subscribe: SubscribeTrack::new(),
							datagrams,
							stream_error: None,
							resuming: false,
						},
					});
				}
				ServingStep::Resolved(resolved) => match &mut resolved.step {
					ResolvedStep::Subscribe {
						track,
						subscribe,
						datagrams,
						stream_error,
						resuming,
					} => {
						let resuming = *resuming;
						let mut selected = if stream_error.is_some() {
							None
						} else {
							let result = match track {
								Ok(track) => subscribe
									.poll(waiter, &request.publisher, stream, track, &request.msg)
									.map(|res| res.map(|res| res.map(|(serve, edge)| (serve, edge, track.clone())))),
								Err(unserved) => Poll::Ready(Some(Err((*unserved).into()))),
							};
							match result {
								Poll::Ready(Some(Ok(found))) => Some(found),
								Poll::Ready(Some(Err(err))) => {
									// A relayed name's datagram track is asked for only once its stream
									// track is not found at a source that keeps the kinds apart, as a
									// lite-05/06 publisher does. A source that carries both kinds on one
									// subscription already refused both, and any other refusal stands.
									let broadcast = &resolved.broadcast;
									if !broadcast.has_local_datagrams() {
										*datagrams = None;
										if err.is_absent()
											&& broadcast.distinguishes_kinds()
											&& request.publisher.session.max_datagram_size() > 0
											&& let Ok(mut asked) = broadcast.datagrams(&request.msg.track_name)
										{
											asked.set_priority(super::priority::from_wire(
												request.msg.subscriber_priority,
											));
											*datagrams = Some(asked);
										}
									}
									*stream_error = Some(err);
									None
								}
								Poll::Ready(None) => {
									return Poll::Ready(Ok(if resuming {
										Subscribed::Served(Served::Track(Ok(())), request.opened())
									} else {
										Subscribed::Withdrawn
									}));
								}
								Poll::Pending => None,
							}
						};
						let broadcast = &resolved.broadcast;
						// A local name's datagram track answers once no producer serves its stream
						// track; a relayed one's only after the stream track was not found.
						let datagram_only = match broadcast.has_local_datagrams() {
							true => !broadcast.publishes_track(&request.msg.track_name),
							// Only a not-found stream track left a reader to answer with.
							false => stream_error.is_some(),
						};
						if !datagram_only && stream_error.is_some() {
							*datagrams = None;
						}
						if selected.is_none()
							&& datagram_only && let Some(dg) = datagrams.as_ref()
						{
							let fin_cancels = super::request_stream::fin_cancels(version);
							let info = request
								.publisher
								.poll_until_withdrawn(stream, fin_cancels, waiter, |waiter| dg.poll_info(waiter));
							match info {
								Poll::Ready(None) => {
									return Poll::Ready(Ok(if resuming {
										Subscribed::Served(Served::Track(Ok(())), request.opened())
									} else {
										Subscribed::Withdrawn
									}));
								}
								Poll::Ready(Some(Ok(info))) => {
									let producer = datagram_answer(&request.msg.track_name, &info);
									let cache = producer.consume();
									let mut serve = TrackServe::new(
										request.publisher.session.clone(),
										producer.subscribe(serving_subscription(request.msg.subscriber_priority)),
										request.msg.request_id,
										version,
										ServeRange::default(),
									);
									// Placed for the join alone: a datagram track has no Largest group.
									serve.filter = request.msg.filter;
									serve.datagram_track = Some(producer);
									selected = Some((serve, LiveEdge::default(), cache));
								}
								Poll::Ready(Some(Err(_))) => *datagrams = None,
								Poll::Pending => {}
							}
						}
						let Some((mut serve, edge, cache)) = selected else {
							if datagrams.is_none()
								&& let Some(refusal) = stream_error
							{
								let (err, retry) = (refusal.error().clone(), refusal.retry());
								if resuming {
									resolved.step = Self::resume_failed(request, err, retry)?;
									continue;
								}
								return Poll::Ready(Ok(refused(err, request.msg.rendezvous, true, retry)));
							}
							return Poll::Pending;
						};
						let datagrams = datagrams
							.take()
							.or_else(|| broadcast.datagrams_live(&request.msg.track_name));
						// A source that keeps the kinds apart carries a datagram beside a stream track
						// of its name only as another track, which this draft keys the same way, so
						// the stream track alone answers a name that has one.
						if let Some(datagrams) = datagrams
							&& (serve.datagram_track.is_some() || !broadcast.distinguishes_kinds())
						{
							// A datagram-only answer's reader is this subscription's own demand.
							let demand = broadcast.has_local_datagrams() || serve.datagram_track.is_some();
							serve = serve.with_datagrams(datagrams, demand);
						}
						if resuming {
							serve.opened = request.acked.clone().expect("acked before serving");
							Publisher::buffer_request_ok(&mut stream.writer, edge.largest)?;
							request.save_join(edge.largest, &mut serve);
							resolved.step = ResolvedStep::Resumed { track: serve, cache };
						} else {
							resolved.step = ResolvedStep::Properties {
								track: serve,
								cache,
								edge,
							};
						}
					}
					ResolvedStep::Properties { .. } => {
						let flate = ready!(request.publisher.peer_setup.poll_get(waiter)).flate;
						let ServingStep::Resolved(Resolved {
							broadcast,
							step:
								ResolvedStep::Properties {
									track: mut serve,
									cache,
									edge,
								},
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						let properties =
							match track_properties(serve.track.info(), request.msg.properties_wanted, version, flate) {
								Ok(properties) => properties,
								Err(err) => return Poll::Ready(Ok(Subscribed::Refused(err.to_string(), err, None))),
							};
						request.save_join(edge.largest, &mut serve);

						// The fill (when one was requested) runs alongside on its own fetch stream;
						// its failures reset that stream and never touch the subscription. Every
						// subscription a resume makes counts toward the same PUBLISH_DONE.
						let fill = request
							.msg
							.fill
							.filter(|_| request.msg.forward && Filter::is_draft20(version))
							.map(|fill| Fill {
								run: RunFill::new(
									fill_range(fill, request.msg.filter, edge),
									cache,
									serve.ranking.request_id,
								),
								ranking: serve.ranking.clone(),
								opened: serve.opened.clone(),
							});

						// Buffered whole before its first wait, so however the subscription is
						// dropped from here, the request can still end on the wire.
						request.acked = Some(serve.opened.clone());
						let stream = &mut request.stream;
						stream.writer.buffer_message(
							ietf::SubscribeOk::ID,
							&ietf::SubscribeOk {
								track_alias: request.msg.request_id.0,
								// The subscription floor and FETCH/FILL cap use this same snapshot.
								largest: edge.largest,
								properties,
							},
						)?;
						self.step = ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::SubscribeOk { track: serve, fill },
						});
					}
					ResolvedStep::SubscribeOk { .. } => {
						ready!(stream.writer.poll_flush(waiter))?;
						let ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::SubscribeOk { track, fill },
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						match request.msg.forward {
							true => {
								self.step = ServingStep::Resolved(Resolved {
									broadcast,
									step: ResolvedStep::Forward {
										track,
										run: RunSubscription::new(fill),
										_track: None,
									},
								});
							}
							// Unstarted, the fill would still hold the track it serves from.
							false => {
								drop(fill);
								if let Some(subscribed) =
									self.forwarded(broadcast, track, request, Some(Served::Paused(false)))?
								{
									return Poll::Ready(Ok(subscribed));
								}
							}
						}
					}
					ResolvedStep::Forward { track, run, .. } => {
						let served = ready!(run.poll(
							waiter,
							&request.publisher,
							stream,
							track,
							&mut request.request_finished,
							&mut request.messages,
						));
						let ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::Forward { track, .. },
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						if let Some(subscribed) = self.forwarded(broadcast, track, request, served)? {
							return Poll::Ready(Ok(subscribed));
						}
					}
					ResolvedStep::Pausing => {
						ready!(stream.writer.poll_flush(waiter))?;
						resolved.step = ResolvedStep::Paused(WaitResume::new());
					}
					ResolvedStep::Paused(paused) => {
						let resumed = ready!(paused.poll(
							waiter,
							&request.publisher,
							stream,
							&mut request.request_finished,
							&mut request.messages,
							&mut request.msg,
						));
						if let Err(served) = resumed {
							self.step = ServingStep::Done;
							let served = served.unwrap_or(Served::Track(Ok(())));
							return Poll::Ready(Ok(Subscribed::Served(served, request.opened())));
						}
						let broadcast = &resolved.broadcast;
						let datagrams = serving_datagrams(request, broadcast);
						let track = broadcast.lookup(&request.msg.track_name, false);
						resolved.step = ResolvedStep::Subscribe {
							track,
							subscribe: SubscribeTrack::new(),
							datagrams,
							stream_error: None,
							resuming: true,
						};
					}
					ResolvedStep::ResumeFailed(_) => {
						ready!(stream.writer.poll_flush(waiter))?;
						let ServingStep::Resolved(Resolved {
							step: ResolvedStep::ResumeFailed(err),
							..
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						return Poll::Ready(Ok(Subscribed::Served(Served::UpdateFailed(err), request.opened())));
					}
					ResolvedStep::Resumed { .. } => {
						ready!(stream.writer.poll_flush(waiter))?;
						let ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::Resumed { track, cache },
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						self.step = ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::Forward {
								track,
								run: RunSubscription::new(None),
								_track: Some(cache),
							},
						});
					}
					ResolvedStep::EndOfTrack { track, marker, .. } => {
						let written = match marker.poll(waiter, track) {
							Poll::Ready(res) => res,
							Poll::Pending => {
								ready!(request.publisher.poll_ended_cancel(
									stream,
									&mut request.request_finished,
									&mut request.messages,
									waiter,
								));
								Err(Error::Stream(StreamError::Cancel))
							}
						};
						// A failure only costs the subscriber the early boundary.
						if let Err(err) = written {
							tracing::debug!(%err, id = %track.request_id, "end of track failed");
						}
						let ServingStep::Resolved(Resolved {
							step: ResolvedStep::EndOfTrack { track, served, .. },
							..
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						return Poll::Ready(Ok(Self::ended(track, served)));
					}
				},
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				ServingStep::Done => panic!("polled after it resolved"),
			}
		}
	}

	/// Go on from forwarding, which ended as `served` says (`None` when cancelled): pause, or
	/// end the subscription.
	fn forwarded(
		&mut self,
		broadcast: crate::broadcast::Consumer,
		mut serve: TrackServe,
		request: &mut SubscribeRequest,
		served: Option<Served>,
	) -> Result<Option<Subscribed>, Error> {
		// A pause drops the subscription, and its demand with it; a resume subscribes again
		// as a new SUBSCRIBE would, so nothing carries across but the request.
		if let Some(Served::Paused(answer)) = served {
			// What an update changed while forwarding outlives the pause.
			let applied = serve.track.subscription();
			let msg = &mut request.msg;
			msg.subscriber_priority = super::priority::to_wire(applied.policy().priority);
			msg.filter = serve.filter;
			serve.close_groups();
			request.publisher.pause_join(request.join.as_ref());
			drop(serve);
			let step = match answer {
				true => {
					let stream = &mut request.stream;
					Publisher::buffer_request_ok(&mut stream.writer, None)?;
					ResolvedStep::Pausing
				}
				false => ResolvedStep::Paused(WaitResume::new()),
			};
			self.step = ServingStep::Resolved(Resolved { broadcast, step });
			return Ok(None);
		}

		let completed = served.is_some();
		let served = served.unwrap_or(Served::Track(Ok(())));
		if completed && matches!(served, Served::Track(Ok(()))) {
			request.track_ended = true;
			if let Some(end) = serve.end() {
				self.step = ServingStep::Resolved(Resolved {
					broadcast,
					step: ResolvedStep::EndOfTrack {
						track: serve,
						served,
						marker: EndOfTrack::new(end),
					},
				});
				return Ok(None);
			}
		}
		Ok(Some(Self::ended(serve, served)))
	}

	/// Fail the update resuming the subscription with `err`, flushing its answer next. Its
	/// Retry Interval is `retry` when an upstream refusal asked for one.
	fn resume_failed(
		request: &mut SubscribeRequest,
		err: Error,
		retry: Option<Duration>,
	) -> Result<ResolvedStep, Error> {
		let error = subscribe_refusal(track_failure(&err), "resume failed", request.publisher.version, retry);
		let stream = &mut request.stream;
		stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
		Ok(ResolvedStep::ResumeFailed(err))
	}

	/// The subscription ended as `served` says.
	fn ended(mut serve: TrackServe, served: Served) -> Subscribed {
		// PUBLISH_DONE must follow the close of every data stream. A subscription that
		// completed has drained its groups; one that ended early resets the rest here. The
		// fill stream closed when its [`RunSubscription`] dropped it.
		serve.close_groups();
		Subscribed::Served(served, serve.opened())
	}
}

impl SubscribeRequest {
	/// The group streams the subscription opened, counted since SUBSCRIBE_OK.
	fn opened(&self) -> u64 {
		self.acked
			.as_ref()
			.expect("acked before serving")
			.load(Ordering::Relaxed)
	}
}

/// Subscribes to a track as a SUBSCRIBE asks, resolving its filter at the live edge, as a
/// SUBSCRIBE does and each resume of one does again. `None` once the subscriber withdraws
/// the request, since the producer may never answer.
struct SubscribeTrack {
	state: SubscribeTrackState,
}

#[kio::machine(self.state: SubscribeTrackState)]
impl SubscribeTrack {
	fn new() -> Self {
		Self {
			state: SubscribeTrackState::Start,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		track: &track::Consumer,
		msg: &ietf::Subscribe<'_>,
	) -> Poll<Option<Result<(TrackServe, LiveEdge), Failed>>> {
		let setup = wait!(Setup => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| publisher.peer_setup.poll_get(waiter),
		));
		let flate: bool = match setup {
			Some(declared) => declared.flate,
			None => return Poll::Ready(None),
		};
		// A live SUBSCRIBE's NEW_GROUP_REQUEST asks nothing more: subscribing is itself a join,
		// which the track's refresh ratio judges.
		let mut subscription: Subscription =
			serving_subscription(msg.subscriber_priority).ordered(msg.group_order.to_order());
		// A range that resolves without the live edge has a fixed start, which is no join:
		// bound the subscription before subscribing so the ratio never judges it. From the
		// start of its group, so a relay's copy holds the group's head for its other readers,
		// as a live join would; the resolved range trims below.
		let fixed: ServeRange = match filter_range(msg.filter, LiveEdge::default()) {
			Ok(fixed) => fixed,
			Err(err) => return Poll::Ready(Some(Err(err.into()))),
		};
		match fixed.start {
			Some(start) => ServeRange {
				start: Some(Location { object: 0, ..start }),
				..fixed
			}
			.apply(&mut subscription),
			// Every other filter starts at the live edge, which resolves below.
			None => LiveJoin::Latest.apply(&mut subscription),
		}

		// Subscribe before resolving the filter: on a routed broadcast the live edge only
		// becomes readable once the subscription's demand attaches a route, so the edge snapshot
		// has to come after. The resolved range is applied to the preference right below, before
		// anything is served.
		let subscribing: track::Subscribing = track.subscribe(subscription.clone()).into_inner();
		let answer = wait!(Subscribe => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| subscribing.poll_ok(waiter),
		));
		let mut subscribed: track::Subscriber = match answer {
			// A peer reads the end of the subscription as the track's.
			Some(Ok(found)) => found.parked(),
			Some(Err(err)) => return Poll::Ready(Some(Err(subscribing.refusal().unwrap_or_else(|| err.into())))),
			None => return Poll::Ready(None),
		};

		// A relay's copy that went idle cannot say where its live edge is until its route
		// answers again; answering from its cache would advertise a stale one.
		let live = wait!(Live => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| subscribed.poll_live(waiter),
		));
		if live.is_none() {
			return Poll::Ready(None);
		}

		// The filter and any fill are relative to the live edge, so snapshot it once: the fill
		// ends exactly where a Next Object subscription begins, which is what lets the draft's
		// current-group join (Next Object plus a StartGroup=1 fill) cover the group with no gap
		// and no overlap.
		let edge = live_edge(track);
		// Refused above, before subscribing, as anything else that counts groups back.
		let Ok(mut range) = filter_range(msg.filter, edge) else {
			return Poll::Ready(Some(Err(Error::Stream(StreamError::NotSupported).into())));
		};
		let fill = msg
			.fill
			.filter(|_| msg.forward && Filter::is_draft20(publisher.version))
			.map(|fill| fill_range(fill, msg.filter, edge));
		if let Some(next) = range.fill_tail(fill, edge) {
			range.start = Some(next);
		}
		let knows_edge = subscribed.knows_edge(&kio::Waiter::noop());
		let join = range.request(&mut subscription, msg.filter, edge, knows_edge, None);
		let _ = subscribed.update(subscription);
		// Serve the track while reading updates; only abrupt closure cancels on draft-22. A
		// fill or joining FETCH ranks in the same subscription as the group it carries.
		let mut serve = TrackServe::new(
			publisher.session.clone(),
			subscribed,
			msg.request_id,
			publisher.version,
			range,
		)
		.compression(flate)
		.ranked(publisher.priority.clone());
		serve.filter = msg.filter;
		serve.join = join;
		// A fixed start is no join, so its NEW_GROUP_REQUEST asks as an update's would.
		if fixed.start.is_some()
			&& let Some(value) = msg.new_group
		{
			serve.request_new_group(value);
		}
		Poll::Ready(Some(Ok((serve, edge))))
	}
}

/// Serves a subscription's track while answering its updates, until the track and its fills
/// finish, the request ends, or an update pauses it. `None` once the subscriber cancels or
/// the session closes.
///
/// After SUBSCRIBE_OK the peer may send a REQUEST_UPDATE carrying a fresh session token. It
/// verifies in the background while the update is answered at once: a token only adds to the
/// scope, and the caller's guard ends the request once the scope no longer covers it.
struct RunSubscription {
	/// The fill the SUBSCRIBE asked for, until it finishes.
	fill: Option<Fill>,
	/// The fills updates asked for.
	fills: crate::util::TaskSet,
	fills_done: bool,
	/// An update asking for a fill, held until the fills and the group being opened finish.
	waiting: Option<super::request_stream::Update>,
	/// Each turn may apply a REQUEST_UPDATE, so a peer streaming them must not hold the
	/// session's other tasks.
	budget: kio::coop::Budget,
	state: RunState,
}

enum RunState {
	/// Starting a turn.
	Next,
	/// Waiting for what the turn resolves to.
	Turn,
	/// Flushing an update's answer, then starting its fill, or ending as given. Boxed: it
	/// dwarfs the other states.
	Answer(Box<std::result::Result<Option<SubscriptionFill>, Served>>),
}

impl RunSubscription {
	fn new(fill: Option<Fill>) -> Self {
		Self {
			fill,
			fills: crate::util::TaskSet::owned(),
			fills_done: true,
			waiting: None,
			budget: kio::coop::Budget::new(32),
			state: RunState::Next,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		serve: &mut TrackServe,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
	) -> Poll<Option<Served>> {
		// What one turn of the loop resolved to.
		enum Turn {
			// The track and any fill finished, or the stream failed.
			Served(Result<(), Error>),
			// The peer cancelled, or the session ended.
			Cancelled,
			// A REQUEST_UPDATE, already decoded.
			Update(super::request_stream::Update),
		}

		loop {
			match &mut self.state {
				RunState::Next => {
					ready!(self.budget.poll_yield(waiter));
					self.state = RunState::Turn;
				}
				RunState::Turn => {
					let turn = 'turn: {
						if publisher.session.poll_closed(waiter).is_ready() {
							break 'turn Turn::Cancelled;
						}
						if stream.writer.poll_closed(waiter).is_ready() {
							break 'turn Turn::Cancelled;
						}
						if let Some(fill) = &mut self.fill
							&& fill.poll(waiter, publisher).is_ready()
						{
							self.fill = None;
						}
						if !self.fills_done && self.fills.poll(waiter).is_ready() {
							self.fills_done = true;
						}
						if self.fill.is_none()
							&& self.fills_done && serve.tail.is_none()
							&& serve.opening.is_none()
							&& let Some(update) = self.waiting.take()
						{
							break 'turn Turn::Update(update);
						}
						if self.waiting.is_none() {
							match publisher.poll_update(stream, finished, messages, waiter) {
								Poll::Ready(UpdateRead::Update(update)) => break 'turn Turn::Update(update),
								Poll::Ready(UpdateRead::Cancelled) => break 'turn Turn::Cancelled,
								Poll::Ready(UpdateRead::Failed(err)) => break 'turn Turn::Served(Err(err)),
								Poll::Pending => {}
							}
						}

						let served = serve.poll(waiter);
						if self.fill.is_none()
							&& self.fills_done && serve.tail.is_none()
							&& serve.opening.is_none()
							&& let Some(update) = self.waiting.take()
						{
							break 'turn Turn::Update(update);
						}
						match served {
							Poll::Ready(res) if self.fill.is_none() && self.fills_done && self.waiting.is_none() => {
								Turn::Served(res)
							}
							_ => return Poll::Pending,
						}
					};
					self.state = RunState::Next;

					match turn {
						Turn::Served(res) => return Poll::Ready(Some(Served::Track(res))),
						Turn::Cancelled => return Poll::Ready(None),
						Turn::Update(update)
							if update.fill.is_some()
								&& (self.fill.is_some()
									|| !self.fills_done || serve.tail.is_some()
									|| serve.opening.is_some()) =>
						{
							self.waiting = Some(update);
						}
						Turn::Update(update) => {
							let applied = match publisher.apply_subscription_update(&mut stream.writer, serve, update) {
								Ok(applied) => applied,
								Err(err) => return Poll::Ready(Some(Served::Track(Err(err)))),
							};
							match (applied.answered, applied.then) {
								(true, then) => self.state = RunState::Answer(Box::new(then)),
								(false, Err(served)) => return Poll::Ready(Some(served)),
								(false, Ok(fill)) => self.start_fill(publisher, fill),
							}
						}
					}
				}
				RunState::Answer(_) => {
					let flushed = ready!(stream.writer.poll_flush(waiter));
					let RunState::Answer(then) = std::mem::replace(&mut self.state, RunState::Next) else {
						unreachable!("matched above");
					};
					if let Err(err) = flushed {
						return Poll::Ready(Some(Served::Track(Err(err))));
					}
					match *then {
						Err(served) => return Poll::Ready(Some(served)),
						Ok(fill) => self.start_fill(publisher, fill),
					}
				}
			}
		}
	}

	/// Start the fill an update asked for, if any, alongside the others.
	fn start_fill(&mut self, publisher: &Publisher, fill: Option<SubscriptionFill>) {
		let Some(fill) = fill else {
			return;
		};
		let publisher = publisher.clone();
		let mut fill = Fill {
			run: RunFill::new(fill.fill, fill.track, fill.request_id),
			ranking: fill.ranking,
			opened: fill.opened,
		};
		self.fills
			.push(move |waiter: &kio::Waiter| fill.poll(waiter, &publisher));
		self.fills_done = false;
	}
}

/// Holds a paused SUBSCRIBE, answering its updates, until one resumes it, or returns how the
/// request ended (`None` when cancelled).
///
/// A paused subscription holds nothing upstream. Its priority, max age and authority can
/// change while it waits; serving parameters are applied on resume.
struct WaitResume {
	/// Each update is answered, so a peer streaming them must not hold the session's other
	/// tasks.
	budget: kio::coop::Budget,
	state: PausedState,
}

enum PausedState {
	/// Starting a turn.
	Next,
	/// Waiting for the next update.
	Turn,
	/// Flushing an update's answer, then waiting on, or ending as given.
	Answer(Option<Served>),
}

impl WaitResume {
	fn new() -> Self {
		Self {
			budget: kio::coop::Budget::new(32),
			state: PausedState::Next,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		msg: &mut ietf::Subscribe<'_>,
	) -> Poll<std::result::Result<(), Option<Served>>> {
		let failed = |err| Poll::Ready(Err(Some(Served::Track(Err(err)))));
		loop {
			match &mut self.state {
				PausedState::Next => {
					ready!(self.budget.poll_yield(waiter));
					self.state = PausedState::Turn;
					continue;
				}
				PausedState::Answer(_) => {
					let flushed = ready!(stream.writer.poll_flush(waiter));
					let PausedState::Answer(then) = std::mem::replace(&mut self.state, PausedState::Next) else {
						unreachable!("matched above");
					};
					if let Err(err) = flushed {
						return failed(err);
					}
					if let Some(served) = then {
						return Poll::Ready(Err(Some(served)));
					}
					continue;
				}
				PausedState::Turn => {}
			}
			let read = 'read: {
				if publisher.session.poll_closed(waiter).is_ready() {
					break 'read UpdateRead::Cancelled;
				}
				if stream.writer.poll_closed(waiter).is_ready() {
					break 'read UpdateRead::Cancelled;
				}
				ready!(publisher.poll_update(stream, finished, messages, waiter))
			};
			self.state = PausedState::Next;

			let update = match read {
				UpdateRead::Update(update) => update,
				UpdateRead::Cancelled => return Poll::Ready(Err(None)),
				UpdateRead::Failed(err) => return failed(err),
			};
			let paused = "REQUEST_UPDATE parameters not supported while paused";
			let refused = match update.refused {
				Some(err) => Some((err, paused)),
				None if update.filter.is_some() || update.fill.is_some() || update.new_group.is_some() => {
					Some((Error::Stream(StreamError::NotSupported), paused))
				}
				None => None,
			};
			if let Some((err, reason)) = refused {
				if let Err(err) = publisher.buffer_subscribe_error(&mut stream.writer, &err, reason) {
					return failed(err);
				}
				self.state = PausedState::Answer(Some(Served::UpdateFailed(Error::Stream(StreamError::NotSupported))));
				continue;
			}
			if let Some(priority) = update.priority {
				msg.subscriber_priority = priority;
			}
			// A session token only adds to the scope, so the update is answered without its verdict.
			if let Some(token) = update.authorization_token {
				publisher.auth.verify_background(token.0);
			}
			if update.forward == Some(true) {
				return Poll::Ready(Ok(()));
			}
			if let Err(err) = Publisher::buffer_request_ok(&mut stream.writer, None) {
				return failed(err);
			}
			self.state = PausedState::Answer(None);
		}
	}
}

/// An update [`Publisher::apply_subscription_update`] applied.
struct Applied {
	/// Its answer is buffered, to flush before going on.
	answered: bool,
	/// How the request goes on: a fill to start, or how it ends.
	then: std::result::Result<Option<SubscriptionFill>, Served>,
}

/// Ends a subscription on the wire with the PUBLISH_DONE its end reports, resolving to how
/// serving ended. The stream closes only once no verification holds the request's credit,
/// and once a [`Retain`] lets go of its join.
struct WritePublishDone {
	/// How serving ended.
	res: Option<Result<(), Error>>,
	/// Let go once the request closes or its authorization lapses, even while a peer holding
	/// back flow control parks PUBLISH_DONE.
	retain: Option<Retain>,
	state: PublishDoneState,
}

enum PublishDoneState {
	/// Flushing PUBLISH_DONE, unless it failed to buffer.
	Flush {
		stream: Stream<Transport, Version>,
		buffered: bool,
	},
	/// Waiting for the kept join and the request's credit to let go.
	Release(Stream<Transport, Version>),
	/// PUBLISH_DONE is the last thing on this stream, so it needs the acknowledgement too.
	/// `None` when the stream failed to finish.
	Close {
		_reader: crate::coding::Reader<crate::transport::boxed::RecvStream, Version>,
		closing: Option<crate::coding::Closing<crate::transport::boxed::SendStream, Version>>,
	},
	Done,
}

impl WritePublishDone {
	fn new(
		mut stream: Stream<Transport, Version>,
		version: Version,
		served: Served,
		streams: u64,
		retain: Option<Retain>,
	) -> Self {
		let (status, reason) = served.status(version);
		let res = match served {
			Served::Track(res) => res,
			Served::UpdateFailed(err) => Err(err),
			Served::Paused(_) => Ok(()),
		};
		let done = ietf::PublishDone {
			status_code: status.code(),
			stream_count: streams,
			reason_phrase: reason.into(),
		};
		let buffered = stream.writer.buffer_message(ietf::PublishDone::ID, &done).is_ok();
		Self {
			res: Some(res),
			retain,
			state: PublishDoneState::Flush { stream, buffered },
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		credit: &kio::Producer<()>,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				PublishDoneState::Flush { stream, buffered } => {
					if let Some(kept) = &mut self.retain
						&& (stream.reader.poll_discard(waiter).is_ready() || kept.poll_lapsed(waiter).is_ready())
					{
						self.retain = None;
					}
					if *buffered {
						let _ = ready!(stream.writer.poll_flush(waiter));
					}
					let PublishDoneState::Flush { stream, .. } =
						std::mem::replace(&mut self.state, PublishDoneState::Done)
					else {
						unreachable!("matched above");
					};
					self.state = PublishDoneState::Release(stream);
				}
				PublishDoneState::Release(stream) => {
					if let Some(retain) = &mut self.retain {
						ready!(publisher.poll_retain_join(waiter, stream, retain));
						self.retain = None;
					}
					// The peer learns the subscription ended at once, but the stream holds its
					// credit until the application lets go of every token it took for it.
					ready!(publisher.poll_released(waiter, credit));
					let PublishDoneState::Release(stream) = std::mem::replace(&mut self.state, PublishDoneState::Done)
					else {
						unreachable!("matched above");
					};
					let Stream { writer, reader } = stream;
					self.state = PublishDoneState::Close {
						_reader: reader,
						closing: writer.closing().ok(),
					};
				}
				PublishDoneState::Close { closing, .. } => {
					if let Some(closing) = closing {
						let _ = ready!(closing.poll(waiter));
					}
					self.state = PublishDoneState::Done;
					return Poll::Ready(self.res.take().expect("resolves once"));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				PublishDoneState::Done => panic!("polled after it resolved"),
			}
		}
	}
}

/// Serves the largest group's head on its own draft-22 fetch stream.
///
/// A fill is a promise once requested. An empty range opens no stream, but a range we
/// cannot serve still opens one and resets it right after the FETCH_HEADER, the
/// draft's fill-failure signal. Nothing here touches the subscription either way.
///
/// Counts its stream into `opened` once it opens, like a group stream, so
/// PUBLISH_DONE's Stream Count includes it however the subscription ends. It ranks in
/// its subscription's `ranking` as the group it fills.
struct RunFill {
	fill: FillServe,
	track: track::Consumer,
	request_id: RequestId,
	open: crate::transport::open::Open,
	state: RunFillState,
}

/// The fetch stream a fill writes, ranked as the group it fills.
type FillStream = Writer<Ranked<crate::transport::boxed::SendStream>, Version>;

#[kio::machine(self.state: RunFillState)]
impl RunFill {
	fn new(fill: FillServe, track: track::Consumer, request_id: RequestId) -> Self {
		Self {
			fill,
			track,
			request_id,
			open: Default::default(),
			state: RunFillState::Start,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		ranking: &Ranking<GroupOf<Transport>>,
		opened: &AtomicU64,
	) -> Poll<()> {
		let priority: i8 = *ranking.priority.read();
		let mut rank: Option<Rank<GroupOf<Transport>>> = match self.fill {
			FillServe::Empty => return Poll::Ready(()),
			FillServe::Range { start, .. } => Some(ranking.rank(start)),
			// Only the refusal goes out on its stream, so it competes with nothing.
			FillServe::Unsupported => None,
		};
		let opening = wait!(Open => publisher.session.poll_open_uni(
			&mut self.open,
			waiter,
			rank.as_mut().map(Rank::options).unwrap_or_default(),
		));
		let stream = match opening {
			Ok(stream) => stream,
			Err(err) => {
				tracing::debug!(err = %publisher.version.transport_error(err), fill = %self.request_id, "fill stream failed to open");
				return Poll::Ready(());
			}
		};
		opened.fetch_add(1, Ordering::Relaxed);
		let mut writer: FillStream = Writer::new(Ranked::new(stream, rank), publisher.version);

		if let Err(err) = writer.buffer_varint(FetchHeader::TYPE) {
			return self.fail(writer, err);
		}
		let typed = wait!(Type => writer.poll_flush(waiter));
		if let Err(err) = typed.and_then(|()| {
			writer.buffer(&FetchHeader {
				request_id: self.request_id,
			})
		}) {
			return self.fail(writer, err);
		}
		let headed = wait!(Header => writer.poll_flush(waiter));
		if let Err(err) = headed {
			return self.fail(writer, err);
		}

		// Resolved already: the subscription this fills described the track.
		let resolving: track::Resolving = self.track.info().into_inner();
		let resolved = wait!(Info => resolving.poll_ok(waiter));
		let publisher_priority: u8 = match resolved {
			Ok(info) => super::priority::to_wire(info.priority),
			Err(err) => return self.fail(writer, err),
		};
		let FillServe::Range { start, last, until } = self.fill else {
			return self.fail(writer, Error::Stream(StreamError::NotSupported));
		};
		let start: Location = start;
		let last: u64 = last;
		let until: Option<u64> = until;
		let setup = wait!(Setup => publisher.peer_setup.poll_get(waiter));
		let flate: bool = setup.flate;
		// The last group is found first, as a range FETCH's is, and the ones below it read
		// as the stream reaches them.
		let asked: FetchRange = FetchRange {
			start,
			end: Location {
				group: last,
				object: until.unwrap_or(0),
			},
		};
		// A fill capped inside its last group, as at Largest Object, or within one group reads
		// that group whole, while a wider whole-group fill ends where a range does: with the
		// last group it reaches.
		let found_last = match start.group == last || until.is_some() {
			true => Ok(FindLast::whole(&self.track, last, priority, flate)),
			false => FindLast::new(&self.track, asked, priority, flate, None),
		};
		let mut find: Result<FindLast, Error> = found_last;
		let found = wait!(Fetch => match find {
			Ok(find) => find.poll(waiter, &self.track),
			Err(err) => Poll::Ready(Err(err.clone())),
		});
		let (last, compressed): (u64, Option<group::Consumer>) = match found {
			Ok((_, key, group)) => (key, Some(group)),
			// Its last group is lost, which costs a wider fill only that group.
			Err(err) if start.group < asked.end.group => {
				tracing::debug!(%err, fill = %self.request_id, "fill is missing its last group");
				(asked.end.group, None)
			}
			Err(err) => return self.fail(writer, err),
		};
		// Keys past the last group reached were never produced, so it is read whole.
		let until = until.filter(|_| last == asked.end.group);
		let range: FetchRange = FetchRange {
			start,
			end: Location {
				group: last,
				object: until.unwrap_or(0),
			},
		};
		let slice = GroupSlice {
			skip: range.skip(last),
			until,
		};
		// A whole group read to its end is known to end there (draft-23 section 3.2.2).
		let tail = (ietf::FetchObject::has_group_end(publisher.version) && until.is_none())
			.then_some(ietf::FetchObject::EndOfGroup { track: false });
		let started = compressed
			.map(|group| FetchGroupWrite::new(group, last, slice, publisher.version, publisher_priority))
			.transpose()
			.and_then(|write| {
				let write = write.map(|write| write.ending(tail));
				let groups = start.group..FetchRangeWrite::below_end(range, write.as_ref());
				let below = RangeSource::new(&self.track, groups, priority, flate, Missing::Mark)?;
				Ok(FetchRangeWrite::new(
					&self.track,
					range,
					below,
					write,
					publisher.version,
					publisher_priority,
				))
			});
		let mut write: FetchRangeWrite = match started {
			Ok(write) => write,
			Err(err) => return self.fail(writer, err),
		};
		let done = wait!(Write => write.poll(waiter, writer));
		if let Err(err) = done {
			return self.fail(writer, err);
		}
		// Keeps the stream, and its rank, until the acknowledgement: unlike [`Writer::close`],
		// cancelling resets it as a cancelled group stream's is.
		if let Err(err) = writer.finish() {
			tracing::debug!(%err, fill = %self.request_id, "fill stream close failed");
			return Poll::Ready(());
		}
		// Or until the group expires with bytes unacknowledged: stale bytes must not hold the
		// connection, but a bare FIN holds none, and resetting it can turn clean EOF into loss.
		let closed = wait!(Settle => match writer.poll_close(waiter) {
			Poll::Pending if write.poll_stale(waiter) && !writer.acknowledged() => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			closed => closed,
		});
		match closed {
			Ok(()) => tracing::debug!(fill = %self.request_id, "fill complete"),
			Err(err) => return self.fail(writer, err),
		}
		Poll::Ready(())
	}

	/// Reset the fill's `stream` with `err`, the draft's fill-failure signal.
	fn fail(&self, stream: FillStream, err: Error) -> Poll<()> {
		tracing::debug!(%err, fill = %self.request_id, "fill failed, resetting its stream");
		stream.abort(&err);
		Poll::Ready(())
	}
}

/// A [`RunFill`] with the subscription state it ranks and counts in, so it runs on its own.
struct Fill {
	run: RunFill,
	ranking: Ranking<GroupOf<Transport>>,
	opened: Arc<AtomicU64>,
}

impl Fill {
	fn poll(&mut self, waiter: &kio::Waiter, publisher: &Publisher) -> Poll<()> {
		self.run.poll(waiter, publisher, &self.ranking, &self.opened)
	}
}

/// Deliver the refusal `buffered` on `stream`, all a refused request carries, logging a
/// failure as `failed`. A counted request stays in `serve` until it ends.
fn deliver_refusal(
	mut stream: Stream<Transport, Version>,
	buffered: Result<(), Error>,
	mut serve: Option<Serve>,
	failed: &'static str,
) -> crate::util::BoxTask {
	let mut buffered = buffered.err();
	let mut deliver = super::request_stream::Deliver::new();
	Box::new(move |waiter: &kio::Waiter| {
		let res = match buffered.take() {
			Some(err) => Err(err),
			None => ready!(deliver.poll(waiter, &mut stream.writer)),
		};
		if let Err(err) = res {
			tracing::debug!(%err, "{failed}");
		}
		drop(serve.take());
		Poll::Ready(())
	})
}

impl Publisher {
	pub fn new(
		runtime: crate::clock::Deadlines,
		session: Transport,
		origin: origin::Consumer,
		control: Control,
		peer_node: crate::NodeId,
		peer_setup: peer::PeerSetup,
		version: Version,
	) -> Self {
		Self {
			withdrawal: Default::default(),
			runtime,
			session,
			self_origin: crate::Hop::from(origin.node()),
			// Serving the peer is not a local reader asking to discover anything.
			origin: origin.serving(),
			control,
			peer_node,
			peer_setup,
			joins: Default::default(),
			version,
			auth: crate::auth::Link::new(false),
			owed: Default::default(),
			subscriptions: Default::default(),
			priority: Default::default(),
		}
	}

	/// Mark a paused subscription for joining FETCHes: draft-18 section 5.1 refuses one
	/// unless the subscription forwards.
	fn pause_join(&self, join: Option<&Join<GroupOf<Transport>>>) {
		if let Some(join) = join {
			join.joins.lock().insert(join.request_id, Some(Joined::Empty));
		}
	}

	/// Bound what we publish by the grant this session's tokens earn.
	pub fn with_auth(mut self, auth: crate::auth::Link) -> Self {
		self.auth = auth;
		self
	}

	/// What the peer declared in its SETUP.
	///
	/// Resolves only once the peer's SETUP arrives, because the extension changes the
	/// NAMESPACE encoding: nothing can be advertised until we know whether the peer speaks it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<cluster::Peer> {
		self.peer_setup.poll_get(waiter).map(|peer| peer.cluster)
	}

	/// Whether the peer requires advertisements to be solicited, from the same SETUP.
	///
	/// Blocks on it for the same reason [`Self::peer`] does: this decides whether the
	/// first advertisement is sent unasked, so it cannot be guessed and corrected later.
	fn poll_requires_solicitation(&self, waiter: &kio::Waiter) -> Poll<bool> {
		self.peer_setup
			.poll_get(waiter)
			.map(|peer| peer.solicit.unwrap_or(false))
	}

	/// The origin to serve this peer's subscriptions from: sources whose hop chain flows
	/// through the peer are excluded, so a subscription is never handed data that already
	/// flowed through the subscriber.
	///
	/// The same exclusion the announce path applies (see [`Self::select`]), which is what
	/// keeps advertised paths truthful and prevents subscription cycles of any length.
	pub(super) fn poll_serving_origin(&self, waiter: &kio::Waiter) -> Poll<origin::Consumer> {
		self.poll_peer(waiter).map(|peer| self.excluding(&peer))
	}

	/// Resolve a request's broadcast while the peer still wants the answer, a FIN withdrawing it
	/// where `fin_cancels`.
	#[cfg(test)]
	async fn resolve(
		&self,
		stream: &mut Stream<Transport, Version>,
		fin_cancels: bool,
		path: &crate::Path,
	) -> Result<Option<crate::broadcast::Consumer>, Error> {
		let mut resolve = Resolve::new(self.session.clone(), path.clone(), fin_cancels);
		kio::wait(|waiter| resolve.poll(waiter, self, stream, None)).await
	}

	/// Our origin handle with [`Self::exclude`] applied, the view both the data plane
	/// and the announce loops read this peer's routes through.
	fn excluding(&self, peer: &cluster::Peer) -> origin::Consumer {
		self.origin.clone().excluding(self.exclude(peer))
	}

	/// `origin` as advertised to this peer: never its own routes back (split horizon),
	/// and under MoQ Cluster only the routes with room for our hop under the origin's
	/// cap, so selection falls back to a shorter route instead of withdrawing.
	fn advertising(&self, origin: origin::Consumer, peer: &cluster::Peer) -> origin::Consumer {
		let origin = origin.excluding(self.exclude(peer));
		match peer.negotiated() {
			true => origin.forwardable(),
			false => origin,
		}
	}

	/// The Hop ID whose paths must not be advertised (or served) back to this peer.
	///
	/// A peer that declared an identity supplies its own; otherwise fall back to the one
	/// we assigned it (a fresh per-session id, or one pinned with `Client::with_peer_node`
	/// or `Request::with_peer_node`), since moq-transport carries no identity
	/// of its own. A peer that declared the reserved 0 declared no identity, so it takes
	/// the fallback like any other anonymous peer.
	fn exclude(&self, peer: &cluster::Peer) -> crate::Hop {
		peer.identity().unwrap_or(self.peer_node.into())
	}

	/// Pick what to advertise to this peer for one route.
	///
	/// The origin's announce cursor already filters routes through the peer
	/// (control-plane split horizon); this only shapes what the wire can carry.
	fn select(&self, route: &crate::origin::RouteInfo, peer: &cluster::Peer) -> Advert {
		// A route that already passed through us is a reflection. The origin
		// filters these on receive, so this is defensive.
		if self.self_origin != crate::Hop::UNKNOWN && route.hops.contains(&self.self_origin) {
			return Advert::None;
		}

		if !peer.negotiated() {
			return Advert::Some(ietf::AdvertParams { cluster: None });
		}

		let cost = route.cost.value();
		// Our own Hop ID is always the last entry, so the peer reconstructs the full
		// path. A chain with no room left is a loop in all but name.
		match cluster::Advert::forward(&route.hops, cost, self.self_origin) {
			Ok(advert) => Advert::Some(ietf::AdvertParams { cluster: Some(advert) }),
			Err(_) => Advert::None,
		}
	}

	/// The task serving an incoming bidi stream dispatched by the session.
	pub(super) fn handle_stream(
		&self,
		id: u64,
		body: ietf::Body,
		stream: Stream<Transport, Version>,
	) -> Result<crate::util::BoxTask, Error> {
		let this = self.clone();
		let mut data = body.decoder(this.version);
		// Count at dispatch so close cannot pass a request waiting for its first poll.
		let serve = matches!(id, ietf::Subscribe::ID | ietf::Fetch::ID).then(|| {
			self.owed.fetch_add(1, Ordering::Relaxed);
			Serve {
				owed: self.owed.clone(),
				_working: self.session.work().start(),
			}
		});
		let task: crate::util::BoxTask = match id {
			ietf::Subscribe::ID => {
				let msg = match ietf::Subscribe::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::Subscribe, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received subscribe");
				let gate = this.origin.request_gate(&this.auth, &msg.track_namespace, None);
				let id = msg.request_id;
				let mut task = this.serve_subscribe_stream(stream, msg.into_owned(), gate);
				let mut serve = serve;
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(task.poll(waiter)) {
						tracing::debug!(%id, %err, "subscribe stream error");
					}
					drop(serve.take());
					Poll::Ready(())
				})
			}
			ietf::Fetch::ID => {
				let msg = match ietf::Fetch::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::Fetch, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received fetch");
				let gate = this.fetch_gate(&msg);
				// Owned, since the task outlives the body it was read from.
				let msg = msg.into_owned();
				let mut task = FetchServe::new(this, stream, msg, gate);
				let mut serve = serve;
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(task.poll(waiter)) {
						tracing::debug!(%err, "fetch stream error");
					}
					drop(serve.take());
					Poll::Ready(())
				})
			}
			ietf::SubscribeNamespace::ID => {
				let msg = match ietf::SubscribeNamespace::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						let kind = request::Kind::SubscribeNamespace;
						return Ok(this.reject_token(stream, kind, err, serve));
					}
					decoded => decoded?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received subscribe_namespace");
				let gate = crate::auth::Gate::new(
					this.auth.clone(),
					msg.namespace.clone(),
					crate::auth::Direction::Publish,
				);
				let session = this.session.clone();
				let mut task = NamespaceServe::new(this, stream, msg, gate);
				Box::new(move |waiter: &kio::Waiter| {
					match ready!(task.poll(waiter)) {
						// Such as a malformed answer to an advertisement this request solicited.
						Err(err) if super::subscriber::is_protocol_violation(&err) => session.close(
							super::error::to_session_code(&crate::SessionError::from(&err)),
							&err.to_string(),
						),
						Err(err) => tracing::debug!(%err, "subscribe_namespace stream error"),
						Ok(()) => {}
					}
					Poll::Ready(())
				})
			}
			ietf::SubscribeTracks::ID => {
				let msg = match ietf::SubscribeTracks::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						let kind = request::Kind::SubscribeNamespace;
						return Ok(this.reject_token(stream, kind, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received subscribe_tracks");
				// We list no tracks by PUBLISH, so each listing is refused on its own and the
				// session stays up. Decoded first, so a refusal still admits its Request ID.
				let error =
					super::namespace::refusal(&msg.prefix, this.version).unwrap_or_else(|| ietf::RequestError {
						error_code: request::NOT_SUPPORTED,
						reason_phrase: "SUBSCRIBE_TRACKS is not supported".into(),
						retry_interval: 0,
					});
				let mut stream = stream;
				let buffered = stream.writer.buffer_message(ietf::RequestError::ID, &error);
				deliver_refusal(stream, buffered, serve, "subscribe_tracks refusal failed")
			}
			ietf::TrackStatus::ID => {
				let msg = match ietf::TrackStatus::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::TrackStatus, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received track_status");
				let gate = this.origin.request_gate(&this.auth, &msg.track_namespace, None);
				// Owned, since the task outlives the body it was read from.
				let msg = msg.into_owned();
				let mut task = TrackStatusServe::new(this, stream, msg, gate);
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(task.poll(waiter)) {
						tracing::debug!(%err, "track_status stream error");
					}
					Poll::Ready(())
				})
			}
			_ => {
				tracing::warn!(id, "unexpected bidi stream type for publisher");
				return Err(Error::UnexpectedStream);
			}
		};
		Ok(task)
	}

	/// Refuse a request whose AUTHORIZATION TOKEN repeats (section 8.9), which unlike any
	/// other decode error leaves the session open.
	fn reject_token(
		&self,
		mut stream: Stream<Transport, Version>,
		kind: request::Kind,
		err: DecodeError,
		serve: Option<Serve>,
	) -> crate::util::BoxTask {
		let reason = super::token::reason(&err);
		let buffered =
			super::request_stream::buffer_error(&mut stream.writer, kind, &Error::Decode(err), reason, self.version);
		deliver_refusal(stream, buffered, serve, "token refusal failed")
	}

	/// Handle a SUBSCRIBE on its bidi stream.
	#[cfg(test)]
	fn run_subscribe_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Subscribe<'static>,
	) -> impl std::future::Future<Output = Result<(), Error>> {
		let gate = self.origin.request_gate(&self.auth, &msg.track_namespace, None);
		let mut serve = self.serve_subscribe_stream(stream, msg, gate);
		kio::wait(move |waiter| serve.poll(waiter))
	}

	/// Serve a SUBSCRIBE on its bidi stream.
	fn serve_subscribe_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Subscribe<'static>,
		gate: origin::Admission,
	) -> SubscribeServe {
		// Register during dispatch, before either request task can be polled.
		let join = (!Filter::is_draft20(self.version)).then(|| self.register_join(msg.request_id));
		let messages = super::request_stream::Messages::new(self.session.clone());
		SubscribeServe::Open {
			request: SubscribeRequest {
				publisher: self,
				stream,
				msg,
				gate,
				join,
				credit: Default::default(),
				request_finished: false,
				messages,
				acked: None,
				track_ended: false,
			},
			state: SubscribeState::Start,
		}
	}

	/// Ready once the requester withdraws the request on `stream` or `session` closes, without
	/// reading anything it sent meanwhile.
	fn poll_withdrawn(
		&self,
		session: &mut Transport,
		stream: &mut Stream<Transport, Version>,
		fin_cancels: bool,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		if session.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		super::request_stream::poll_withdrawn(stream, fin_cancels, waiter)
	}

	/// Poll `step` of a request's setup, or `None` once [`Self::poll_withdrawn`] is ready.
	fn poll_until_withdrawn<T>(
		&self,
		stream: &mut Stream<Transport, Version>,
		fin_cancels: bool,
		waiter: &kio::Waiter,
		step: impl FnOnce(&kio::Waiter) -> Poll<T>,
	) -> Poll<Option<T>> {
		if self.session.poll_closed(waiter).is_ready()
			|| super::request_stream::poll_withdrawn(stream, fin_cancels, waiter).is_ready()
		{
			return Poll::Ready(None);
		}
		step(waiter).map(Some)
	}

	/// Ready once no token verification holds `credit`'s request any more, or the session
	/// closes.
	#[cfg_attr(feature = "async", kio::wrapper)]
	fn poll_released(&self, waiter: &kio::Waiter, credit: &kio::Producer<()>) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() || credit.poll_wanted_changed(waiter, true).is_ready() {
			return Poll::Ready(());
		}
		Poll::Pending
	}

	/// Ready once the subscriber closes a finished subscription's request, the session closes,
	/// or what authorized the subscription stops covering it, ending the join `retain` keeps.
	fn poll_retain_join(
		&self,
		waiter: &kio::Waiter,
		stream: &mut Stream<Transport, Version>,
		retain: &mut Retain,
	) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() || stream.writer.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		// An update that crossed PUBLISH_DONE is skipped, since nothing answers it now; the
		// subscriber's FIN or a reset ends the request.
		if stream.reader.poll_discard(waiter).is_ready() {
			return Poll::Ready(());
		}
		retain.poll_lapsed(waiter)
	}

	/// Ready once the requester cancels a subscription whose run ended, or the session closes.
	///
	/// An update that crossed the run's end is dropped unanswered: the PUBLISH_DONE that
	/// follows answers it, as it answers one that crossed PUBLISH_DONE itself (see
	/// [`Self::poll_retain_join`]). Ending the session over it would cost every other
	/// subscription a benign race.
	fn poll_ended_cancel(
		&self,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() || stream.writer.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		let mut budget = kio::coop::Budget::new(32);
		loop {
			ready!(budget.poll_yield(waiter));
			match ready!(self.poll_update(stream, finished, messages, waiter)) {
				UpdateRead::Update(update) => {
					tracing::debug!(id = %update.request_id, "update crossed the end of track");
				}
				UpdateRead::Cancelled | UpdateRead::Failed(_) => return Poll::Ready(()),
			}
		}
	}

	/// Await [`RunSubscription`] with no fill.
	#[cfg(test)]
	async fn run_subscription(
		&self,
		stream: &mut Stream<Transport, Version>,
		serve: &mut TrackServe,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
	) -> Option<Served> {
		let mut run = RunSubscription::new(None);
		kio::wait(|waiter| run.poll(waiter, self, stream, serve, finished, messages)).await
	}

	/// Read the requester's next REQUEST_UPDATE on its request stream, admitting its
	/// Request ID. Pending once the requester finished sending where a FIN does not cancel.
	///
	/// A malformed update, such as one whose AUTHORIZATION TOKEN names an alias, closes the
	/// session rather than only ending this subscription, as the same token on the request
	/// itself would.
	fn poll_update(
		&self,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<UpdateRead> {
		use super::request_stream::{Next, Update};
		// A peer may send any number of GOAWAYs, so skipping them must not hold the task.
		let mut budget = kio::coop::Budget::new(32);
		while !*finished {
			match ready!(stream.reader.poll_decode_maybe::<Next<Update>>(waiter)) {
				Ok(Some(Next::Message(mut update))) => {
					if let Err(err) = self.control.accept(update.request_id) {
						if matches!(err, Error::GoingAway) {
							update.refused = Some(err);
							return Poll::Ready(UpdateRead::Update(update));
						}
						self.session.clone().close(
							super::error::to_session_code(&crate::SessionError::from(&err)),
							"invalid request ID",
						);
						return Poll::Ready(UpdateRead::Failed(err));
					}
					return Poll::Ready(UpdateRead::Update(update));
				}
				Ok(Some(Next::GoAway)) => ready!(budget.poll_yield(waiter)),
				Ok(None) if !super::request_stream::fin_cancels(self.version) => *finished = true,
				Ok(None) => return Poll::Ready(UpdateRead::Cancelled),
				Err(err) => return Poll::Ready(UpdateRead::Failed(messages.failed(err))),
			}
		}
		Poll::Pending
	}

	/// Apply one REQUEST_UPDATE on an in-flight subscription: refuse unsupported parameters,
	/// apply the serving parameters, verify its token in the background, and buffer its answer.
	/// Each answer restores the peer's MAX_REQUEST_UPDATES credit.
	///
	/// An error, or an [`Applied`] that goes on with a [`Served`], is how the request ends.
	fn apply_subscription_update(
		&self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		serve: &mut TrackServe,
		update: super::request_stream::Update,
	) -> Result<Applied, Error> {
		// A token is a session token whatever admitted the request: where tokens decide, it is
		// verified and its grant joins the scope, renewing every request at once.
		let refused = match update.refused.clone() {
			Some(Error::Decode(err)) => Some((super::token::reason(&err), Error::Decode(err))),
			Some(Error::GoingAway) => Some(("going away", Error::GoingAway)),
			Some(err) => Some(("REQUEST_UPDATE parameters not supported", err)),
			// A SUBSCRIBE serves the range it asked for. A subscription we initiated with
			// PUBLISH decodes those parameters itself.
			None if update.fill.is_some() && !Filter::is_draft20(self.version) => Some((
				"REQUEST_UPDATE parameters not supported",
				Error::Stream(StreamError::NotSupported),
			)),
			// The draft forbids it on a track that did not advertise DYNAMIC_GROUPS.
			None if update.new_group.is_some() && !serve.dynamic => Some((
				"NEW_GROUP_REQUEST on a track without DYNAMIC_GROUPS",
				Error::Stream(StreamError::NotSupported),
			)),
			// A paused subscription opens no groups, so one is asked for only as it resumes.
			None if update.new_group.is_some() && update.forward == Some(false) => Some((
				"NEW_GROUP_REQUEST while pausing",
				Error::Stream(StreamError::NotSupported),
			)),
			None => None,
		};
		if let Some((reason, err)) = refused {
			self.buffer_subscribe_error(writer, &err, reason)?;
			// The update failed, which ends the subscription.
			return Ok(Applied {
				answered: true,
				then: Err(Served::UpdateFailed(Error::Stream(StreamError::NotSupported))),
			});
		}
		let fill = if update.filter.is_some() || update.fill.is_some() {
			serve.update_range(&update)?
		} else {
			None
		};
		let largest = fill.as_ref().and_then(|fill| fill.largest);
		if let Some(priority) = update.priority {
			serve.set_priority(super::priority::from_wire(priority))?;
		}
		if let Some(value) = update.new_group {
			serve.request_new_group(value);
		}
		// A session token only adds to the scope, so the update is answered without its verdict.
		if let Some(token) = update.authorization_token {
			self.auth.verify_background(token.0);
		}
		// The caller stops forwarding, then answers.
		if update.forward == Some(false) {
			return Ok(Applied {
				answered: false,
				then: Err(Served::Paused(true)),
			});
		}
		Self::buffer_request_ok(writer, largest)?;
		Ok(Applied {
			answered: true,
			then: Ok(fill),
		})
	}

	/// Buffer the REQUEST_OK answering a REQUEST_UPDATE, carrying the `largest` Location a
	/// resumed subscription now starts from.
	fn buffer_request_ok(
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		largest: Option<Location>,
	) -> Result<(), Error> {
		writer.buffer_message(ietf::RequestOk::ID, &ietf::RequestOk { largest, active: None })
	}

	/// Buffer a subscribe error on the bidi stream writer.
	fn buffer_subscribe_error(
		&self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		err: &Error,
		reason: &str,
	) -> Result<(), Error> {
		super::request_stream::buffer_error(writer, request::Kind::Subscribe, err, reason, self.version)
	}

	/// Await [`RunFill`].
	#[cfg(test)]
	async fn run_fill(
		&self,
		fill: FillServe,
		ranking: &Ranking<GroupOf<Transport>>,
		track: track::Consumer,
		opened: &AtomicU64,
		request_id: RequestId,
	) {
		let mut run = RunFill::new(fill, track, request_id);
		kio::wait(|waiter| run.poll(waiter, self, ranking, opened)).await
	}

	/// Buffer one fetch object's header and properties in the negotiated layout.
	fn buffer_fetch_object(
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
		header: FetchObjectInfo<'_>,
	) -> Result<(), Error> {
		let FetchObjectInfo {
			key,
			object,
			prior,
			priority,
			inflated,
			tie,
			version,
			fields,
			source,
		} = header;
		let properties = match fields {
			Some(fields) => super::object::write_with_tie(&fields.properties, source, version, tie)?,
			None => super::object::own_properties(None, tie.flatten(), version)?,
		};
		let properties = super::object::compression(properties, version, inflated)?;
		let properties = (!properties.is_empty()).then_some(properties);

		let header = match prior {
			// The first object must carry its absolute Group and Object IDs. Include the
			// priority too: "same as the prior object" has no prior to refer to. It is the
			// track's, as a subgroup header's Publisher Priority is.
			FetchPrior::None => ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: Some(key),
				object: Some(object),
				priority: Some(priority),
				properties,
			},
			// Same group and priority; the Object ID is the prior one plus one, or across a
			// gap plus the step, which is at least two and which draft-23 writes less two.
			FetchPrior::Same(step) => ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: None,
				object: step.map(|step| step - ietf::FetchObject::object_delta_bias(version)),
				priority: None,
				properties,
			},
		};

		stream.buffer(&header)
	}

	/// Register a pending subscription until the returned guard drops.
	fn register_join(&self, request_id: RequestId) -> Join<GroupOf<Transport>> {
		self.joins.lock().insert(request_id, None);
		Join {
			joins: self.joins.clone(),
			request_id,
		}
	}

	/// Answer a FETCH: a standalone or filtered range of the named track, or a joining
	/// FETCH's groups up to where its subscription starts.
	///
	/// Its highest group is read before replying: FETCH_OK names where the response ends,
	/// which a range running past the track only learns by reading it, and a refusal can
	/// still replace it until then.
	fn fetch_gate(&self, msg: &ietf::Fetch<'_>) -> FetchGate {
		match &msg.fetch_type {
			FetchType::Standalone { namespace, .. } | FetchType::Filtered { namespace, .. } => {
				FetchGate::Standalone(self.origin.request_gate(&self.auth, namespace, None))
			}
			FetchType::RelativeJoining {
				subscriber_request_id, ..
			}
			| FetchType::AbsoluteJoining {
				subscriber_request_id, ..
			} => FetchGate::Joining {
				id: *subscriber_request_id,
				auth: self.auth.clone(),
			},
		}
	}

	#[cfg(test)]
	async fn run_fetch_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Fetch<'static>,
	) -> Result<(), Error> {
		let gate = self.fetch_gate(&msg);
		self.serve_fetch_stream(stream, msg, gate).await
	}

	/// Await [`FetchServe`].
	#[cfg(test)]
	async fn serve_fetch_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	) -> Result<(), Error> {
		let mut serve = FetchServe::new(self, stream, msg, admission);
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// Answer a TRACK_STATUS with what a SUBSCRIBE_OK for the track would carry, without
	/// subscribing.
	///
	/// The track resolves as it would for a SUBSCRIBE, so a relay asks its upstream for a
	/// track it does not hold yet and the answer waits on that. The Largest Location is
	/// whatever the cache holds now: nothing waits for a fresher one.
	#[cfg(test)]
	fn run_track_status_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::TrackStatus<'static>,
	) -> impl std::future::Future<Output = Result<(), Error>> {
		let gate = self.origin.request_gate(&self.auth, &msg.track_namespace, None);
		self.serve_track_status_stream(stream, msg, gate)
	}

	/// Await [`TrackStatusServe`].
	#[cfg(test)]
	async fn serve_track_status_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::TrackStatus<'static>,
		gate: origin::Admission,
	) -> Result<(), Error> {
		let mut serve = TrackStatusServe::new(self, stream, msg, gate);
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// Bring the peer's view of one namespace in line with the current selection.
	///
	/// A loop writing inline (answering a SUBSCRIBE_NAMESPACE) re-sends
	/// NAMESPACE on that stream, which the receiver treats as a replacement, and
	/// retracts with NAMESPACE_DONE. Otherwise each advertisement rides its own
	/// PUBLISH_NAMESPACE request: an update is a REQUEST_UPDATE **on the stream that
	/// already carries it**, since a second stream would leave two claiming one
	/// namespace, and a withdrawal cancels the request.
	///
	/// Inline messages are only buffered, for the loop to flush before its next event. An
	/// advertisement that needs a stream of its own is returned, for the loop to open one
	/// and finish it with [`Self::advertised`].
	fn sync_namespace(
		&self,
		ns: &mut Namespaces,
		suffix: &crate::Path,
		path: &crate::Path,
	) -> Result<Option<Advertise>, Error> {
		let Some((advert, auth)) = self.offer(ns, suffix, path) else {
			return Ok(None);
		};
		let negotiated = ns.negotiated();
		let Some(watch) = ns.watched.get(suffix) else {
			return Ok(None);
		};
		let refused = watch.refused;
		let wanted = advert.wanted();
		let held = watch.sent.wanted();
		let request = ns.requests.get(suffix);
		let held_auth = request.as_ref().and_then(|request| request.auth.clone());
		let unchanged = advert == watch.sent && auth == held_auth;
		// moq-transport renames a request's auth with REQUEST_UPDATE, but cannot name one on
		// a request that had none, nor drop one: those withdraw the request and make it
		// again.
		// Nor can an update name another original publisher: a moq-cluster-01 receiver
		// closes the session over one, so that withdraws and advertises again too.
		let reroots = advert.reroots(&watch.sent);
		let restart = (held_auth != auth && (held_auth.is_none() || auth.is_none())) || reroots;

		// Keep one opening advertisement per namespace. Its answer reconciles the latest
		// route, so route churn cannot accumulate replacement streams behind a stalled write.
		if wanted && request.is_some_and(|request| !request.accepted) {
			return Ok(None);
		}

		// An update already waiting or in flight carries whatever is current once it goes
		// out, and its answer brings the loop back here for anything after that.
		if wanted
			&& !restart
			&& let Some(request) = ns.requests.get_mut(suffix)
			&& !unchanged
		{
			if !request.queued && request.pending.is_none() {
				request.queued = true;
				ns.updates.push_back(suffix.clone());
			}
			return Ok(None);
		}

		if unchanged {
			// Nothing to send. A namespace that is no longer advertisable is no longer
			// pending either, and leaving that set would keep the retry timer armed
			// forever for a wire message that can never happen.
			if !wanted {
				ns.watched.get_mut(suffix).expect("watched").deferred = false;
			}
			return Ok(None);
		}

		// A fresh offer waits for what the refusal asked for, whatever brought us back.
		// Only withdrawing and re-announcing clears it, since that builds a fresh entry.
		// Still pending: a grant that narrowed in the meantime cleared `deferred`, and the
		// retry timer is all that brings the namespace back once the wait is over.
		if wanted && !held && !refused.offerable(self.runtime.now()) {
			ns.watched.get_mut(suffix).expect("watched").deferred = refused.pending();
			return Ok(None);
		}

		let absolute = self.origin.root().rejoin(path);
		// Only a PUBLISH_NAMESPACE request or an update to one can be refused; everything
		// else below either rides a stream the peer already accepted or says nothing at all.
		let refused = watch.refused;
		let advertise = |advert: Advert| Advertise {
			suffix: suffix.clone(),
			path: path.clone(),
			advert,
			auth,
			wanted,
		};
		let sent = match &mut ns.target {
			Target::Requests => {
				match (advert.wanted(), ns.requests.get_mut(suffix)) {
					(false, _) => {
						if held {
							tracing::debug!(broadcast = %absolute, "namespace_done");
						}
						self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
					}
					(true, Some(_)) => {
						tracing::debug!(broadcast = %absolute, "publish_namespace restart");
						self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
						return Ok(Some(advertise(advert)));
					}
					(true, None) => {
						tracing::debug!(broadcast = %absolute, "publish_namespace");
						return Ok(Some(advertise(advert)));
					}
				}
				Self::requested(ns, suffix, advert)
			}
			Target::Inline(stream) => {
				match (advert.wanted(), held) {
					(true, _) => {
						if reroots {
							tracing::debug!(broadcast = %absolute, "namespace_done (publisher changed)");
							stream.writer.buffer_message(
								ietf::NamespaceDone::ID,
								&ietf::NamespaceDone { suffix: suffix.clone() },
							)?;
						}
						tracing::debug!(broadcast = %absolute, "namespace");
						stream.writer.buffer_message(
							ietf::Namespace::ID,
							&ietf::Namespace {
								suffix: suffix.clone(),
								params: negotiated.extended().then(|| advert.params()),
							},
						)?;
					}
					(false, true) => {
						tracing::debug!(broadcast = %absolute, "namespace_done");
						stream
							.writer
							.buffer_message(ietf::NamespaceDone::ID, &ietf::NamespaceDone { suffix: suffix.clone() })?;
					}
					// Never advertised and still not advertisable: nothing to say.
					(false, false) => {}
				}
				advert
			}
		};
		Self::record(ns, suffix, wanted, refused, sent);
		Ok(None)
	}

	/// Finish [`Self::sync_namespace`]'s advertisement once its stream opened, or gave up.
	fn advertised(
		&self,
		ns: &mut Namespaces,
		advertise: Advertise,
		stream: Option<Stream<Transport, Version>>,
	) -> Result<(), Error> {
		let Advertise {
			suffix,
			path,
			advert,
			auth,
			wanted,
		} = advertise;
		let refused = self.advertise_namespace(ns, &path, suffix.clone(), advert.params(), auth, stream)?;
		let sent = Self::requested(ns, &suffix, advert);
		Self::record(ns, &suffix, wanted, refused, sent);
		Ok(())
	}

	/// What the peer holds once a PUBLISH_NAMESPACE request was made, withdrawn, or refused.
	fn requested(ns: &mut Namespaces, suffix: &crate::Path, advert: Advert) -> Advert {
		// Drive the first write too, and keep reading once idle for the peer's end or an
		// unexpected message.
		if ns.requests.contains_key(suffix) {
			ns.woken.suffixes.lock().unwrap().push(suffix.clone());
		}
		// The peer can reject a fresh PUBLISH_NAMESPACE or an update, which leaves
		// no request behind. Record each buffered advertisement now, so withdrawal
		// cancels it even before its first message leaves.
		match ns.requests.contains_key(suffix) {
			true => advert,
			false => Advert::None,
		}
	}

	/// Record what was `sent` for one namespace the peer should hold if `wanted`.
	fn record(ns: &mut Namespaces, suffix: &crate::Path, wanted: bool, refused: Refused, sent: Advert) {
		// A refusal past the clock's range outranks the retry timer; anything else the peer
		// should hold and does not comes back on one.
		let watch = ns.watched.get_mut(suffix).expect("watched");
		watch.refused = refused;
		watch.deferred = wanted && !sent.wanted() && refused.pending();
		watch.sent = sent;
	}

	/// Buffer a PUBLISH_NAMESPACE on `stream`, the one [`Opening`] got for it, and register
	/// that with the announce loop, so a withdrawal never waits for send credit or the
	/// peer's answer.
	fn advertise_namespace(
		&self,
		ns: &mut Namespaces,
		path: &crate::Path,
		suffix: crate::Path,
		params: ietf::AdvertParams,
		auth: Option<crate::auth::Credential>,
		stream: Option<Stream<Transport, Version>>,
	) -> Result<Refused, Error> {
		let Some(mut request) = stream else {
			tracing::debug!(broadcast = %crate::path::Rooted(self.origin.root(), path), "no stream for the advertisement");
			return Ok(Refused::No);
		};
		let request_id = self.control.next_request_id();
		if let Err(err) = request.writer.buffer_message(
			ietf::PublishNamespace::ID,
			&ietf::PublishNamespace {
				request_id,
				track_namespace: path.clone(),
				params,
				authorization_token: auth.as_ref().and_then(|auth| self.request_token(auth)),
			},
		) {
			tracing::debug!(broadcast = %crate::path::Rooted(self.origin.root(), path), %err, "advertisement failed");
			return Ok(ns.watched.get_mut(&suffix).expect("watched").lapsed(self.runtime.now()));
		}
		ns.requests.insert(
			suffix.clone(),
			NamespaceRequest {
				messages: super::request_stream::Messages::new(self.session.clone()),
				answer: None,
				path: path.clone(),
				stream: request,
				auth,
				accepted: false,
				queued: false,
				pending: Some(NamespacePending::Writing { _auth: None }),
				waker: ns.woken.waker(suffix),
				park: kio::Park::default(),
			},
		);
		Ok(Refused::No)
	}

	/// What the peer should hold for one namespace: the advertisement, and the auth its
	/// PUBLISH_NAMESPACE request carries. `None` when the namespace is not watched.
	///
	/// Nothing our grant does not cover reaches the wire, and a shrink withdraws it. Only a
	/// request carries an auth, and only one this session's handle issued: any other route
	/// is advertised under the session's scope.
	fn offer(
		&self,
		ns: &Namespaces,
		suffix: &crate::Path,
		path: &crate::Path,
	) -> Option<(Advert, Option<crate::auth::Credential>)> {
		let watch = ns.watched.get(suffix)?;
		let advert = match ns.permitted(path) {
			true => self.select(&watch.route, &ns.peer),
			false => Advert::None,
		};
		let auth = match (&ns.target, advert.wanted()) {
			(Target::Requests, true) => watch
				.route
				.auth
				.as_ref()
				.filter(|auth| self.auth.token(auth).is_some())
				.cloned(),
			_ => None,
		};
		Some((advert, auth))
	}

	/// The `AUTHORIZATION TOKEN` a request names `auth` with, by value.
	fn request_token(&self, auth: &crate::auth::Credential) -> Option<super::token::RequestToken> {
		let token = self.auth.token(auth)?;
		Some(super::token::RequestToken(crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: token.to_vec(),
		}))
	}

	/// Drop queued updates that no longer have anything to send, so the next one to take
	/// a request ID is one that will use it: drafts before 17 require the next ID.
	///
	/// Returns the namespaces whose update would now name another original publisher,
	/// which no update may carry: the caller syncs them, withdrawing and advertising again.
	fn prune_updates(&self, ns: &mut Namespaces, prefix: &crate::Path) -> Vec<crate::Path> {
		let mut rerooted = Vec::new();
		while let Some(suffix) = ns.updates.front() {
			let mut reroots = false;
			let wants = ns.requests.get(suffix).is_some_and(|request| {
				request.queued
					&& request.pending.is_none()
					&& ns.watched.get(suffix).is_some_and(|watch| {
						self.offer(ns, suffix, &prefix.rejoin(suffix))
							.is_some_and(|(advert, auth)| {
								reroots = advert.reroots(&watch.sent);
								!reroots && advert.wanted() && (advert != watch.sent || auth != request.auth)
							})
					})
			});
			if wants {
				break;
			}
			let suffix = ns.updates.pop_front().expect("checked non-empty");
			if let Some(request) = ns.requests.get_mut(&suffix) {
				request.queued = false;
			}
			if reroots {
				rerooted.push(suffix);
			}
		}
		rerooted
	}

	/// Send the update waiting at the front of the queue with `request_id`: REQUEST_UPDATE
	/// on the request that carries the namespace, with only what changed since the peer's
	/// copy. Its answer arrives through [`Self::poll_answer`] while the loop carries on.
	///
	/// One update is outstanding per request, which satisfies any MAX_REQUEST_UPDATES the
	/// peer set without reading it. It never names another original publisher:
	/// [`Self::prune_updates`] sends that through [`Self::sync_namespace`] instead.
	fn send_update(&self, ns: &mut Namespaces, prefix: &crate::Path, request_id: RequestId) -> Result<(), Error> {
		let suffix = ns.updates.pop_front().expect("allocated for a queued update");
		let Some((advert, auth)) = self.offer(ns, &suffix, &prefix.rejoin(&suffix)) else {
			return Ok(());
		};
		let (Some(request), Some(watch)) = (ns.requests.get_mut(&suffix), ns.watched.get_mut(&suffix)) else {
			return Ok(());
		};
		request.queued = false;
		let mut update = match (advert.params().cluster, watch.sent.params().cluster) {
			(Some(next), Some(held)) => ietf::PublishNamespaceUpdate::between(request_id, &held, &next),
			_ => ietf::PublishNamespaceUpdate {
				request_id,
				hops: None,
				cost: None,
				authorization_token: None,
			},
		};
		if auth != request.auth {
			update.authorization_token = auth.as_ref().and_then(|auth| self.request_token(auth));
		}
		tracing::debug!(broadcast = %crate::path::Rooted(self.origin.root(), &request.path), "publish_namespace update");
		let written = request
			.stream
			.writer
			.buffer_message(ietf::PublishNamespaceUpdate::ID, &update);
		if let Err(err) = written {
			// An unencodable update ends only this advertisement; the retry re-offers it
			// fresh, carrying the complete parameters.
			tracing::debug!(%err, "publish_namespace update not sent");
			self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
			if let Some(watch) = ns.watched.get_mut(&suffix) {
				watch.refused = Refused::No;
				watch.deferred = Refused::No.pending();
				watch.sent = Advert::None;
			}
			return Ok(());
		}

		// Keep one buffered update until the peer answers it.
		request.pending = Some(NamespacePending::Writing {
			_auth: std::mem::replace(&mut request.auth, auth),
		});
		watch.sent = advert;
		// Marked woken, so the loop's next pass reads the answer it may already have.
		ns.woken.suffixes.lock().unwrap().push(suffix);
		Ok(())
	}

	/// Flush writes and read answers, polling only the requests that woke.
	fn poll_answer(
		requests: &mut HashMap<crate::Path, NamespaceRequest>,
		inflight: &mut VecDeque<(crate::clock::Instant, crate::Path)>,
		woken: &Arc<Woken>,
		now: crate::clock::Instant,
		waiter: &kio::Waiter,
	) -> Poll<(crate::Path, Result<Answer, Error>)> {
		// Registered before the take, so a wake landing between them is not lost.
		*woken.owner.lock().unwrap() = Some(waiter.waker().clone());
		let mut suffixes = std::mem::take(&mut *woken.suffixes.lock().unwrap());
		while let Some(suffix) = suffixes.pop() {
			let Some(request) = requests.get_mut(&suffix) else {
				continue;
			};
			// Parked on the request, so its registrations outlive this pass while it waits.
			let cx = std::task::Context::from_waker(&request.waker);
			let answer = request.park.poll(&cx, |waiter| {
				let written = request.stream.writer.poll_flush(waiter);
				if matches!(&written, Poll::Ready(Ok(())))
					&& matches!(request.pending, Some(NamespacePending::Writing { .. }))
				{
					let deadline = now.saturating_add(ADVERTISE_TIMEOUT);
					request.pending = Some(NamespacePending::Answer(deadline));
					inflight.push_back((deadline, suffix.clone()));
				}
				match written {
					Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
					Poll::Ready(Ok(())) if request.answer.is_some() => Poll::Ready(Ok(request.answer.take())),
					_ => loop {
						let answer = request.messages.poll_next(&mut request.stream.reader, waiter);
						match answer {
							Poll::Ready(Ok(Some(_))) if request.answer.is_some() => {
								break Poll::Ready(Err(request.messages.failed(Error::UnexpectedMessage)));
							}
							Poll::Ready(Ok(Some(framed)))
								if written.is_pending() && framed.0 == ietf::RequestOk::ID =>
							{
								// An early OK must not admit another update or replacement behind
								// this blocked write. Keep one, while still reading peer terminals.
								request.answer = Some(framed);
							}
							answer => break answer,
						}
					},
				}
			});
			if let Poll::Ready(answer) = answer {
				// The rest stay woken for the next pass, and so does this one, whose park let go.
				woken.suffixes.lock().unwrap().append(&mut suffixes);
				let answer = answer.and_then(|answer| {
					if answer.is_some() && request.pending.is_none() {
						return Err(request.messages.failed(Error::UnexpectedMessage));
					}
					Ok(answer.map_or(Answer::Ended, Answer::Message))
				});
				woken.suffixes.lock().unwrap().push(suffix.clone());
				return Poll::Ready((suffix, answer));
			}
		}
		while let Some((deadline, suffix)) = inflight.front() {
			let current = matches!(
				requests.get(suffix).and_then(|request| request.pending.as_ref()),
				Some(NamespacePending::Answer(at)) if at == deadline
			);
			if current && now < *deadline {
				break;
			}
			let (_, suffix) = inflight.pop_front().expect("just peeked");
			if current {
				return Poll::Ready((suffix, Ok(Answer::Late)));
			}
		}
		Poll::Pending
	}

	/// Apply an advertisement or update's answer: an OK keeps the namespace, and a
	/// REQUEST_ERROR closed the stream and withdrew the advertisement (moq-transport Section
	/// 9.5.1), so the request is dropped and the retry re-offers it fresh. An unanswered
	/// update is dropped the same way, since a peer that ignored it cannot be assumed to hold
	/// either version, and so is one the peer cancelled instead of answering. An idle
	/// advertisement the peer ends waits out its own growing backoff before coming back.
	///
	/// Returns the advertisement an OK leaves to make, as [`Self::sync_namespace`] does.
	fn answered(
		&self,
		ns: &mut Namespaces,
		prefix: &crate::Path,
		suffix: crate::Path,
		answer: Result<Answer, Error>,
	) -> Result<Option<Advertise>, Error> {
		let Some(request) = ns.requests.get_mut(&suffix) else {
			return Ok(None);
		};
		let initial = !request.accepted;
		let idle = request.pending.take().is_none();
		let absolute = self.origin.root().rejoin(&request.path);

		// A reset stream ends only this request, like a FIN; a malformed answer is the peer's
		// violation and still ends the loop.
		let answer = match answer {
			Err(err) if !super::subscriber::is_protocol_violation(&err) => {
				tracing::debug!(broadcast = %absolute, %err, "advertisement stream ended");
				Answer::Ended
			}
			answer => answer?,
		};
		let refused = match answer {
			Answer::Late => {
				tracing::debug!(broadcast = %absolute, "no answer to the advertisement");
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
				Refused::No
			}
			Answer::Ended if idle || initial => {
				tracing::debug!(broadcast = %absolute, "advertisement ended");
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
				let now = self.runtime.now();
				ns.watched
					.get_mut(&suffix)
					.map_or(Refused::No, |watch| watch.lapsed(now))
			}
			Answer::Ended => {
				tracing::debug!(broadcast = %absolute, "update cancelled");
				// The peer closed its side; closing ours completes the withdrawal.
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
				Refused::No
			}
			Answer::Message(super::request_stream::Framed(type_id, body)) => {
				match type_id {
					ietf::RequestOk::ID => {
						let msg: ietf::RequestOk = body
							.message(self.version)
							.map_err(|err| request.messages.failed(err.into()))?;
						tracing::debug!(message = ?msg, "publish_namespace ok");
						request.accepted = true;
						// Taken: the next refusal starts its wait over.
						if let Some(watch) = ns.watched.get_mut(&suffix) {
							watch.reoffer = REOFFER_BASE;
						}
						// Whatever changed while it was in flight goes out next.
						return self.sync_namespace(ns, &suffix, &prefix.rejoin(&suffix));
					}
					ietf::RequestError::ID => {
						let msg: ietf::RequestError = body
							.message(self.version)
							.map_err(|err| request.messages.failed(err.into()))?;
						tracing::warn!(message = ?msg, "publish_namespace error");
						// The peer closed its side; closing ours completes the withdrawal.
						self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
						let now = self.runtime.now();
						ns.watched
							.get_mut(&suffix)
							.map_or(Refused::No, |watch| watch.declined(msg.retry_interval, now))
					}
					_ => return Err(request.messages.failed(Error::UnexpectedMessage)),
				}
			}
		};

		if let Some(watch) = ns.watched.get_mut(&suffix) {
			watch.refused = refused;
			watch.deferred = refused.pending();
			watch.sent = Advert::None;
		}
		Ok(None)
	}

	pub(super) fn stats(&self) -> &crate::stats::Session {
		self.origin.stats()
	}

	/// Withdraw an advertised namespace: NAMESPACE_DONE inline, buffered for the loop to
	/// flush, or end the request that carried it.
	fn withdraw_namespace(
		&self,
		target: &mut Target,
		requests: &mut HashMap<crate::Path, NamespaceRequest>,
		suffix: crate::Path,
	) -> Result<(), Error> {
		match target {
			Target::Requests => {
				if let Some(request) = requests.remove(&suffix) {
					end_request(request.stream);
				}
			}
			Target::Inline(stream) => {
				stream
					.writer
					.buffer_message(ietf::NamespaceDone::ID, &ietf::NamespaceDone { suffix })?;
			}
		}
		Ok(())
	}

	/// Close out every open PUBLISH_NAMESPACE request. A no-op for a loop whose entries
	/// ride the SUBSCRIBE_NAMESPACE stream itself, which retracts them by ending.
	fn withdraw_requests(
		&self,
		target: &mut Target,
		requests: &mut HashMap<crate::Path, NamespaceRequest>,
		watched: &mut HashMap<crate::Path, Watched>,
	) {
		let suffixes: Vec<crate::Path> = match target {
			Target::Requests => requests.keys().cloned().collect(),
			Target::Inline(_) => watched
				.iter()
				.filter(|(_, watch)| watch.sent.wanted())
				.map(|(suffix, _)| suffix.clone())
				.collect(),
		};
		for suffix in suffixes {
			let _ = self.withdraw_namespace(target, requests, suffix.clone());
			if let Some(watch) = watched.get_mut(&suffix) {
				watch.sent = Advert::None;
			}
		}
	}

	/// [`PublishNamespaces`] as a future, for tests.
	#[cfg(test)]
	pub async fn run_publish_namespaces(self) -> Result<(), Error> {
		let mut run = PublishNamespaces::new(self);
		kio::wait(|waiter| run.poll(waiter)).await
	}

	/// Handle a SUBSCRIBE_NAMESPACE on its bidi stream.
	///
	/// All the announce state is local to this task (mirroring `lite::Publisher`'s
	/// announce handling): whatever this subscription advertised is withdrawn
	/// when its stream ends. Every match is a NAMESPACE on this stream, whatever the
	/// peer's SETUP said.
	#[cfg(test)]
	async fn run_subscribe_namespace_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::SubscribeNamespace,
	) -> Result<(), Error> {
		let gate = crate::auth::Gate::new(
			self.auth.clone(),
			msg.namespace.clone(),
			crate::auth::Direction::Publish,
		);
		self.serve_subscribe_namespace_stream(stream, msg, gate).await
	}

	/// Await [`NamespaceServe`].
	#[cfg(test)]
	async fn serve_subscribe_namespace_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::SubscribeNamespace,
		gate: crate::auth::Gate,
	) -> Result<(), Error> {
		let mut serve = NamespaceServe::new(self, stream, msg, gate);
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// Our publish permit as it stands now, with the auth epoch it was read at.
	fn permit_now(&self, gate: Option<&crate::auth::Gate>) -> (crate::auth::Permit, u64) {
		let mut epoch = 0;
		let permit = match gate {
			Some(gate) => gate.poll_permit(&mut epoch, &kio::Waiter::noop()),
			None => self
				.auth
				.poll_permit(crate::auth::Direction::Publish, &mut epoch, &kio::Waiter::noop()),
		};
		match permit {
			Poll::Ready(permit) => (permit, epoch),
			Poll::Pending => (Default::default(), 0),
		}
	}

	/// The routes an announce cursor holds right now, without waiting for more.
	///
	/// A route announced and retracted within the snapshot is left out, and a repeat
	/// keeps its latest metadata, so each path appears once.
	fn snapshot(announced: &mut crate::origin::Routes) -> Vec<crate::announce::Announce> {
		let mut initial = std::collections::BTreeMap::new();
		while let Some(event) = announced.try_next() {
			match event {
				crate::origin::RouteEvent {
					kind:
						crate::origin::RouteKind::Start
						| crate::origin::RouteKind::Update
						| crate::origin::RouteKind::Restart,
					announce: update,
				} => {
					initial.insert(update.prefix.clone(), update);
				}
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
					announce: update,
				} => {
					initial.remove(&update.prefix);
				}
			}
		}
		initial.into_values().collect()
	}

	/// Answer an admitted namespace update: move to the prefix it names, if that is new,
	/// then acknowledge it, buffered for the loop to flush. Returns whether the prefix moved.
	fn rescope(
		&self,
		ns: &mut Namespaces,
		prefix: &mut crate::Path,
		announced: &mut crate::origin::Routes,
		next: Option<crate::Path>,
	) -> Result<bool, Error> {
		let moved = match next.filter(|next| next != prefix) {
			Some(next) => {
				// DONE still names the old prefix. After OK every suffix is relative to the
				// new prefix, so replay the new cursor only after acknowledging.
				let held: Vec<_> = ns
					.watched
					.iter()
					.filter(|(_, watch)| watch.sent.wanted())
					.map(|(suffix, _)| suffix.clone())
					.collect();
				for suffix in held {
					self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix)?;
				}
				ns.watched.clear();
				*prefix = next;
				let origin = self
					.origin
					.scope(&*prefix, &crate::Prefixes::all())
					.unwrap_or_else(|_| self.origin.empty());
				*announced = self.advertising(origin, &ns.peer).discovery(ns.hidden).routes();
				true
			}
			None => false,
		};
		let stream = ns.target.stream().expect("update has a stream");
		stream.writer.buffer_message(
			ietf::RequestOk::ID,
			&ietf::RequestOk {
				largest: None,
				active: None,
			},
		)?;
		Ok(moved)
	}

	/// Reconcile what the peer holds with one route (un)announce. Returns the advertisement
	/// left to make, as [`Self::sync_namespace`] does.
	fn apply_update(
		&self,
		ns: &mut Namespaces,
		prefix: &crate::Path,
		update: crate::announce::Announce,
		active: bool,
	) -> Result<Option<Advertise>, Error> {
		let suffix = update.prefix;
		let path = prefix.rejoin(&suffix);

		if active {
			// A repeat for a live suffix is a metadata update: keep the
			// peer's refusal state and re-run the selection.
			match ns.watched.get_mut(&suffix) {
				Some(watch) => watch.route = update.route,
				None => {
					ns.watched.insert(suffix.clone(), Watched::new(update.route));
				}
			}
			self.sync_namespace(ns, &suffix, &path)
		} else {
			// Only close out namespaces the peer actually saw.
			let held = ns.watched.remove(&suffix).is_some_and(|watch| watch.sent.wanted());
			if held {
				tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "namespace_done");
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix)?;
			}
			Ok(None)
		}
	}
}

/// The track's end, shared by a subscription's group writers so the one serving the end's
/// group can carry the END_OF_TRACK inline.
#[derive(Default)]
struct Terminal {
	end: OnceLock<track::Position>,
	/// A group stream carrying the marker was acknowledged, so no standalone one is needed.
	sent: AtomicBool,
}

struct SubscriptionFill {
	fill: FillServe,
	largest: Option<Location>,
	request_id: RequestId,
	track: track::Consumer,
	ranking: Ranking<GroupOf<Transport>>,
	opened: Arc<AtomicU64>,
}

/// The current group's tail, even when its head was filled rather than arrived live.
struct FillTail {
	start: Location,
	fetch: track::Fetching,
}

/// The stream serving a subscription's highest group, as it was opened.
struct LiveGroup {
	key: u64,
	slice: GroupSlice,
	fate: Arc<OnceLock<Fate>>,
}

/// How a group's stream ended, unset while it still owes objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
	/// A narrowing gave it up before its FIN.
	Retired,
	/// It sent every object it covers, then its FIN.
	Finished,
}

/// The stream carrying on from the last fill, in the group just below the floor it raised.
struct Filled {
	start: Location,
	fate: Arc<OnceLock<Fate>>,
}

/// Resolve a request's broadcast while the peer still wants the answer, `None` once the
/// requester withdraws or the session closes.
struct Resolve {
	session: Transport,
	fin_cancels: bool,
	path: crate::Path,
	state: ResolveState,
}

#[kio::machine(self.state: ResolveState)]
impl Resolve {
	fn new(session: Transport, path: crate::Path, fin_cancels: bool) -> Self {
		Self {
			session,
			path,
			fin_cancels,
			state: ResolveState::Start,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		selected: Option<crate::broadcast::Consumer>,
	) -> Poll<Result<Option<crate::broadcast::Consumer>, Error>> {
		if let Some(broadcast) = selected {
			return Poll::Ready(Ok(Some(broadcast)));
		}
		let origin = wait!(Origin => match publisher.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter) {
			Poll::Ready(()) => Poll::Ready(None),
			Poll::Pending => publisher.poll_serving_origin(waiter).map(Some),
		});
		let Some(origin) = origin else {
			return Poll::Ready(Ok(None));
		};
		// The immediate lookup: answering a peer never starts discovery of its own.
		let requesting: kio::Pending<crate::model::origin::Lookup> = origin.lookup(self.path.clone(), None);
		let found = wait!(Lookup => match publisher.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter) {
			Poll::Ready(()) => Poll::Ready(None),
			Poll::Pending => requesting.poll_ok(waiter).map(Some),
		});
		Poll::Ready(found.transpose())
	}
}

/// Admit a request for what we publish that may carry a session token, keeping its stream
/// credit while a token it waits on verifies. One the scope already covers goes on at once (see
/// [`crate::auth::Gate::present`]).
struct Admit {
	session: Transport,
	fin_cancels: bool,
	/// Held by the verification, so the request keeps its stream credit until it ends.
	credit: kio::Producer<()>,
	state: AdmitState,
}

enum AdmitState {
	/// No token to wait on, or its verdict admitted.
	Admitted,
	Verifying(crate::auth::RequestVerdict),
	/// Withdrawn while verifying: the stream is owed until the acceptor lets go of it.
	Releasing,
}

impl Admit {
	fn new(
		publisher: &Publisher,
		gate: &origin::Admission,
		token: Option<super::token::RequestToken>,
		fin_cancels: bool,
	) -> Self {
		let credit = kio::Producer::<()>::default();
		let hold: crate::auth::Hold = Arc::new(credit.consume());
		let state = match token.and_then(|token| gate.auth.present(token.0, Some(hold), gate.pending())) {
			Some(verdict) => AdmitState::Verifying(verdict),
			None => AdmitState::Admitted,
		};
		Self {
			session: publisher.session.clone(),
			fin_cancels,
			credit,
			state,
		}
	}

	/// Ready with whether to serve the request, false once the requester withdrew it, or
	/// with the refusal to answer it with.
	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		gate: &mut origin::Admission,
	) -> Poll<std::result::Result<bool, crate::auth::Refusal>> {
		if let AdmitState::Verifying(verdict) = &self.state {
			if publisher
				.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter)
				.is_ready()
			{
				self.state = AdmitState::Releasing;
			} else {
				let answer = ready!(verdict.poll_grant(waiter));
				ready!(gate.poll_select(waiter))?;
				self.state = AdmitState::Admitted;
				gate.auth.admit(answer)?;
			}
		}
		match self.state {
			AdmitState::Admitted => {
				if gate.pending()
					&& publisher
						.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter)
						.is_ready()
				{
					return Poll::Ready(Ok(false));
				}
				ready!(gate.poll_select(waiter))?;
				Poll::Ready(Ok(true))
			}
			AdmitState::Verifying(_) => unreachable!("answered above"),
			AdmitState::Releasing => {
				ready!(publisher.poll_released(waiter, &self.credit));
				Poll::Ready(Ok(false))
			}
		}
	}
}

/// Pending until the gate settles the tokens that might admit the request, then why it no
/// longer allows it, if it doesn't.
fn poll_gate_refusal(gate: &mut crate::auth::Gate, waiter: &kio::Waiter) -> Poll<Option<Error>> {
	ready!(gate.poll_ready(waiter));
	Poll::Ready(match gate.poll_refused(waiter) {
		Poll::Ready(err) => Some(err),
		Poll::Pending => None,
	})
}

/// A request stream's answer, finished and waiting for the peer to acknowledge it, while the
/// requester's side stays open.
struct Answered {
	_reader: crate::coding::Reader<crate::transport::boxed::RecvStream, Version>,
	closing: crate::coding::Closing<crate::transport::boxed::SendStream, Version>,
}

impl Answered {
	/// Finish `stream`'s answer, or `None` once that failed: a peer dropping the stream first
	/// is a normal end.
	fn new(stream: Stream<Transport, Version>) -> Option<Self> {
		let Stream { reader, writer } = stream;
		let closing = writer.closing().ok()?;
		Some(Self {
			_reader: reader,
			closing,
		})
	}
}

/// [`PrepareFetch`] owning the track it reads until it is ready.
struct FetchPreparing {
	track: track::Consumer,
	prepare: PrepareFetch,
}

/// The track [`FetchPreparing`] read, with what it found or the refusal and its reason.
type Prepared = (track::Consumer, Result<PreparedFetch, (Error, String)>);

impl FetchPreparing {
	fn new(
		track: track::Consumer,
		range: FetchRange,
		largest_filter: Option<Filter>,
		joined: bool,
		priority: i8,
		compression: bool,
	) -> Self {
		let prepare = PrepareFetch::new(&track, range, largest_filter, joined, priority, compression);
		Self { track, prepare }
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Prepared> {
		let prepared = ready!(self.prepare.poll(waiter, &self.track));
		Poll::Ready((self.track.clone(), prepared))
	}
}

/// What a joining FETCH inherits from the subscription it names.
type JoinedFetch = (
	Location,
	track::Consumer,
	crate::auth::Publication,
	Ranking<GroupOf<Transport>>,
);

/// A joining FETCH's subscription, or the refusal to answer the FETCH with.
type JoinAnswer = Result<JoinedFetch, JoinRefusal>;

/// Why a joining FETCH is refused.
enum JoinRefusal {
	/// It names no subscription, on draft 18: INVALID_JOINING_REQUEST_ID, a code no
	/// [`Error`] names. Later drafts say DOES_NOT_EXIST instead.
	InvalidJoiningRequestId,
	/// Any other refusal, with its reason.
	Error(Error, &'static str),
}

/// Resolve the subscription a joining FETCH names to its saved start, or the refusal to
/// answer the FETCH with.
///
/// Request streams can arrive out of order, so this waits on the subscription's
/// registration, while bounding the lifetime of a request whose subscription never arrives
/// or resolves.
struct Joining {
	/// The subscription registered and is still resolving.
	pending: bool,
	deadline: crate::clock::Deadline,
}

impl Joining {
	fn new(runtime: &crate::clock::Deadlines) -> Self {
		Self {
			pending: false,
			deadline: crate::clock::Deadline::after(runtime, Duration::from_secs(10)),
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		subscribe_id: RequestId,
	) -> Poll<Result<JoinAnswer, Error>> {
		let joined = 'joined: {
			// The request reader is what the subscriber resets; a FIN does not cancel a FETCH
			// (see `FetchOpen::poll`).
			if super::request_stream::poll_cancel(stream, finished, messages, false, waiter).is_ready() {
				break 'joined Err(Error::Stream(StreamError::Cancel));
			}
			let pending = &mut self.pending;
			let joins = publisher.joins.poll(waiter, |joins| match joins.get(&subscribe_id) {
				Some(Some(_)) => Poll::Ready(()),
				Some(None) => {
					*pending = true;
					Poll::Pending
				}
				None if *pending => Poll::Ready(()),
				None => Poll::Pending,
			});
			if let Poll::Ready(joins) = joins {
				break 'joined Ok(joins.get(&subscribe_id).cloned().flatten());
			}
			if self.deadline.poll(waiter).is_ready() {
				break 'joined if self.pending { Err(Error::Timeout) } else { Ok(None) };
			}
			return Poll::Pending;
		};
		let refusal = match joined {
			Err(Error::Timeout) => JoinRefusal::Error(Error::Timeout, "subscription not ready"),
			Err(err) => return Poll::Ready(Err(err)),
			Ok(Some(Joined::Group {
				end,
				cache,
				namespace,
				ranking,
				..
			})) => return Poll::Ready(Ok(Ok((end, cache, namespace, ranking)))),
			Ok(None) => match publisher.version {
				Version::Draft18 => JoinRefusal::InvalidJoiningRequestId,
				_ => JoinRefusal::Error(Error::Stream(StreamError::NotFound), "no such subscription"),
			},
			Ok(Some(Joined::Unsupported)) => {
				JoinRefusal::Error(Error::Stream(StreamError::NotSupported), "joining filter not supported")
			}
			Ok(Some(Joined::Empty)) => JoinRefusal::Error(Error::InvalidRange, "no objects at subscription start"),
		};
		Poll::Ready(Ok(Err(refusal)))
	}
}

/// A standalone FETCH's range, until its track resolves.
struct FetchRequest {
	namespace: crate::Path,
	track: std::borrow::Cow<'static, str>,
	start: Location,
	end: Location,
	/// Draft-22's filter, resolved against the Largest Object once the track is read.
	largest_filter: Option<Filter>,
}

/// What an admitted FETCH stays held to while its groups load and its response is written.
///
/// A joining one is refused if its subscription ends before FETCH_OK. After that the head is
/// already held and the requester can still cancel, so it finishes on its own authority: the
/// gate.
struct Admitted {
	gate: crate::auth::Gate,
	/// The subscription a joining FETCH is refused without, until FETCH_OK.
	subscription: Option<RequestId>,
	ranking: Ranking<GroupOf<Transport>>,
}

impl Admitted {
	fn new(gate: crate::auth::Gate, subscription: Option<RequestId>, ranking: Ranking<GroupOf<Transport>>) -> Self {
		Self {
			gate,
			subscription,
			ranking,
		}
	}

	/// Whether a joining FETCH's subscription ended.
	fn unsubscribed(&self, publisher: &Publisher, waiter: &kio::Waiter) -> bool {
		self.subscription.is_some_and(|id| {
			publisher
				.joins
				.poll(waiter, |joins| match joins.contains_key(&id) {
					true => Poll::Pending,
					false => Poll::Ready(()),
				})
				.is_ready()
		})
	}
}

/// Answer a FETCH: a standalone or filtered range of the named track, or a joining FETCH's
/// groups up to where its subscription starts.
///
/// Its highest group is read before replying: FETCH_OK names where the response ends, which
/// a range running past the track only learns by reading it, and a refusal can still replace
/// it until then.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
enum FetchServe {
	/// Answering on the request stream.
	Open(FetchOpen),
	/// FETCH_OK is the last thing this stream has to say, and [`Writer`] resets on drop:
	/// without the finish the answer is discarded before the peer ever reads it, exactly as
	/// it would be for a refusal.
	Close {
		_track: track::Consumer,
		answered: Answered,
	},
	Done,
}

/// A FETCH being answered on its request stream.
struct FetchOpen {
	publisher: Publisher,
	stream: Stream<Transport, Version>,
	request_id: RequestId,
	priority: i8,
	properties_wanted: bool,
	/// Whether the requester asked for groups newest first, which a range is not served in.
	descending: bool,
	/// Whether the requester finished its side, kept across every phase that watches it for a
	/// cancel.
	finished: bool,
	messages: super::request_stream::Messages,
	state: FetchState,
}

/// How a [`FetchOpen`] leaves its request stream.
enum FetchEnd {
	/// Nothing more to say on it.
	Done,
	/// Reset it with the error: no REQUEST_ERROR can follow FETCH_OK.
	Abort(Error),
	/// Finish it, the response written from the track it read.
	Answered(track::Consumer),
}

#[cfg_attr(
	not(target_arch = "wasm32"),
	expect(
		clippy::large_enum_variant,
		reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
	)
)]
enum FetchState {
	Start {
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	},
	/// Verifying a standalone FETCH's own token.
	Admit {
		admit: Admit,
		gate: origin::Admission,
		request: FetchRequest,
	},
	/// Resolving a standalone FETCH's broadcast under its gate.
	Resolve {
		resolve: Resolve,
		gate: origin::Admission,
		request: FetchRequest,
	},
	/// Waiting on the subscription a joining FETCH names.
	Join {
		joining: Joining,
		fetch_type: FetchType<'static>,
		auth: crate::auth::Link,
		id: RequestId,
	},
	/// Waiting on the peer's SETUP, which says whether it reads compressed objects.
	Setup {
		admitted: Admitted,
		track: track::Consumer,
		range: FetchRange,
		largest_filter: Option<Filter>,
		joined: bool,
	},
	/// Reading the group before FETCH_OK promises it, while a refusal is still possible.
	Prepare {
		admitted: Admitted,
		prepare: FetchPreparing,
		compression: bool,
		joined: bool,
	},
	/// FETCH_OK, raced against the grant: a standalone FETCH whose grant narrows while it
	/// waits on stream credit stops there instead of sending what it no longer may.
	Answer {
		admitted: Admitted,
		/// The track the answer reads, held until the request ends.
		track: track::Consumer,
		/// Taken once buffered.
		ok: Option<ietf::FetchOk>,
		/// Where the response starts, which ranks its stream.
		start: Location,
		write: FetchRangeWrite,
	},
	/// The response on its own stream. Cancellation releases the buffered answer even while
	/// its stream is flow controlled, and a joining one no longer ends with its subscription.
	Respond {
		admitted: Admitted,
		track: track::Consumer,
		respond: FetchRespond,
	},
	Reject(super::request_stream::Deliver),
	/// Between two steps.
	Done,
}

impl FetchServe {
	fn new(
		publisher: Publisher,
		stream: Stream<Transport, Version>,
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	) -> Self {
		let messages = super::request_stream::Messages::new(publisher.session.clone());
		Self::Open(FetchOpen {
			request_id: msg.request_id,
			priority: super::priority::from_wire(msg.subscriber_priority),
			properties_wanted: msg.properties_wanted,
			descending: msg.group_order == ietf::GroupOrder::Descending,
			publisher,
			stream,
			finished: false,
			messages,
			state: FetchState::Start { msg, admission },
		})
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, FetchServe::Done) {
				FetchServe::Open(mut open) => match open.poll(waiter) {
					Poll::Ready(Ok(FetchEnd::Done)) => return Poll::Ready(Ok(())),
					Poll::Ready(Ok(FetchEnd::Abort(err))) => {
						open.stream.writer.abort(&err);
						return Poll::Ready(Err(err));
					}
					Poll::Ready(Ok(FetchEnd::Answered(track))) => match Answered::new(open.stream) {
						Some(answered) => FetchServe::Close {
							_track: track,
							answered,
						},
						None => return Poll::Ready(Ok(())),
					},
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = FetchServe::Open(open);
						return Poll::Pending;
					}
				},
				FetchServe::Close { _track, mut answered } => {
					// The peer dropping the stream first is a normal end.
					if answered.closing.poll(waiter).is_pending() {
						*self = FetchServe::Close { _track, answered };
						return Poll::Pending;
					}
					return Poll::Ready(Ok(()));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				FetchServe::Done => panic!("polled after it finished"),
			};
		}
	}
}

impl FetchOpen {
	/// Refuse the request with `error`, delivered on the following polls.
	fn refuse(&mut self, error: ietf::RequestError<'_>) -> Result<(), Error> {
		self.stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
		self.state = FetchState::Reject(super::request_stream::Deliver::new());
		Ok(())
	}

	/// Refuse the FETCH with `err`. See [`super::request_stream::Deliver`] for why the close is
	/// not optional.
	fn reject(&mut self, err: &Error, reason: &str) -> Result<(), Error> {
		let kind = request::Kind::Fetch;
		super::request_stream::buffer_error(&mut self.stream.writer, kind, err, reason, self.publisher.version)?;
		self.state = FetchState::Reject(super::request_stream::Deliver::new());
		Ok(())
	}

	/// Everything up to the first wait: refusals the request alone decides, then admission.
	fn start(&mut self, msg: ietf::Fetch<'static>, admission: FetchGate) -> Result<(), Error> {
		let version = self.publisher.version;
		let namespace = match &msg.fetch_type {
			FetchType::Standalone { namespace, .. } | FetchType::Filtered { namespace, .. } => Some(namespace),
			_ => None,
		};
		if let Some(error) = namespace.and_then(|namespace| super::namespace::refusal(namespace, version)) {
			return self.refuse(error);
		}

		// Serving a Range Filter unfiltered would deliver objects the subscriber excluded.
		if msg.range_filters {
			return self.refuse(ietf::RequestError {
				error_code: request::INVALID_FILTER,
				reason_phrase: "Range Filters exceed MAX_FILTER_RANGES=0".into(),
				retry_interval: 0,
			});
		}

		// FILL_TIMEOUT is accepted and ignored: a one-group read ends with the group.

		// Draft-22's LOCATION_FILTER is answered as the standalone range it spells. Every other
		// filter ends at the Largest Object, which resolves once the track does.
		let mut largest_filter = None;
		let fetch_type = match msg.fetch_type {
			FetchType::Filtered {
				namespace,
				track,
				filter: Filter::Absolute { start, end: Some(end) },
			} => {
				// The filter's End Object is inclusive, where a standalone one is the last
				// object plus one. Without one, both include the whole End Group.
				let Some(object) = end.object.map_or(Some(0), |object| object.checked_add(1)) else {
					return self.reject(&Error::InvalidRange, "End Object overflows");
				};
				FetchType::Standalone {
					namespace,
					track,
					start,
					end: Location {
						group: end.group,
						object,
					},
				}
			}
			FetchType::Filtered {
				namespace,
				track,
				filter,
			} => {
				largest_filter = Some(filter);
				// Placeholders until the filter resolves against the Largest Object.
				let whole = Location { group: 0, object: 0 };
				FetchType::Standalone {
					namespace,
					track,
					start: whole,
					end: whole,
				}
			}
			other => other,
		};

		// Every FETCH is held to the grant while its groups load and its response is written.
		// A standalone one is also checked here, before it reaches the origin; a joining one
		// was checked when its subscription was.
		self.state = match fetch_type {
			FetchType::Standalone {
				namespace,
				track,
				start,
				end,
			} => {
				let FetchGate::Standalone(gate) = admission else {
					return Err(Error::Stream(StreamError::Unauthorized));
				};
				// A FIN does not cancel a FETCH (see `poll`).
				let admit = Admit::new(&self.publisher, &gate, msg.authorization_token, false);
				FetchState::Admit {
					admit,
					gate,
					request: FetchRequest {
						namespace,
						track,
						start,
						end,
						largest_filter,
					},
				}
			}
			FetchType::RelativeJoining {
				subscriber_request_id, ..
			}
			| FetchType::AbsoluteJoining {
				subscriber_request_id, ..
			} => {
				let FetchGate::Joining { id, auth } = admission else {
					return Err(Error::Stream(StreamError::Unauthorized));
				};
				debug_assert_eq!(id, subscriber_request_id);
				FetchState::Join {
					joining: Joining::new(&self.publisher.runtime),
					fetch_type,
					auth,
					id: subscriber_request_id,
				}
			}
			// Rewritten as standalone above.
			FetchType::Filtered { .. } => {
				return self.reject(&Error::Stream(StreamError::NotSupported), "not supported");
			}
		};
		Ok(())
	}

	/// A standalone FETCH its token admitted: checked against the grant and its range, then
	/// resolved like a SUBSCRIBE, since the peer must have seen the announcement to name it.
	fn admitted(&mut self, gate: origin::Admission, request: FetchRequest) -> Result<(), Error> {
		if !gate.auth.allows() {
			return self.reject(&Error::Stream(StreamError::Unauthorized), "not granted");
		}
		let FetchRequest {
			start,
			end,
			largest_filter,
			..
		} = request;

		// End Object 0 includes the entire End Group, even at the largest Group ID.
		if largest_filter.is_none()
			&& (start.group > end.group || (start.group == end.group && end.object != 0 && start.object >= end.object))
		{
			return self.reject(&Error::InvalidRange, "empty range");
		}

		let resolve = Resolve::new(
			self.publisher.session.clone(),
			request.namespace.clone(),
			false, // A FIN does not cancel a FETCH (see `poll`).
		);
		self.state = FetchState::Resolve { resolve, gate, request };
		Ok(())
	}

	/// Judge the group found for the FETCH, then promise it in FETCH_OK or refuse it. Its
	/// objects stream after FETCH_OK, so a failure from here on resets the response.
	fn answer(
		&mut self,
		admitted: Admitted,
		track: track::Consumer,
		prepared: PreparedFetch,
		compression: bool,
		joined: bool,
	) -> Result<(), Error> {
		let version = self.publisher.version;
		let PreparedFetch {
			range,
			requested,
			info,
			last: group,
			below,
			settled,
		} = prepared;
		let key = range.end.group;
		if self.descending && range.start.group != key {
			return self.reject(&Error::Stream(StreamError::NotSupported), "descending range");
		}
		let (skip, until) = (range.skip(key), range.until(key));
		let properties = match track_properties(&info, self.properties_wanted, version, compression) {
			Ok(properties) => properties,
			Err(err) => return self.reject(&err, &err.to_string()),
		};
		let draft20 = Filter::is_draft20(version);
		// One past the last object the answer carries, with the bound from settlement.
		let (end, until, stop) = match settled {
			FetchSettle::Finished(end) => (Some(end), until, until.map_or(end, |until| until.min(end))),
			FetchSettle::Bounded(until) | FetchSettle::Capped(until) => (None, Some(until), until),
		};
		let stop = stop.max(skip);
		// Only a finished track's final object ends it, never a live track's Largest Object.
		let complete = end.is_some_and(|end| until.is_none_or(|until| until >= end));
		let end_of_track = !joined && complete && track.final_key() == key.checked_add(1);

		let end_location = if joined {
			// The subscription starts at the saved Largest Object, so the prefix of that
			// group has to be here in full or the two leave a gap. A Largest Object that is the
			// group's End of Group status sits one past the last object a FETCH carries, and
			// that status proves nothing follows it.
			let ends_at_status = end == Some(stop)
				&& group.end_object().is_some_and(|status| status.id == stop)
				&& stop.checked_add(1) == Some(range.end.object);
			if stop != range.end.object && !ends_at_status {
				return self.reject(&Error::Stream(StreamError::NotFound), "joining prefix unavailable");
			}
			range.end
		} else if draft20 {
			// Draft-22's End Location is inclusive. An empty answer still covers its start.
			let object = match until {
				// The track's last object as this draft writes it, without a status object.
				Some(until) if end_of_track => (until - 1).min(stop.saturating_sub(1)),
				Some(until) => until - 1,
				None => stop.saturating_sub(1).max(skip),
			};
			Location { group: key, object }
		} else if end_of_track && range.end.object > 0 {
			// A bounded response cannot promise objects past the track's end.
			Location {
				group: key,
				object: stop,
			}
		} else if end_of_track {
			range.end
		} else {
			// Draft-18 section 10.13: the end asked for, unless it is past published data. Keys
			// never produced short of it are covered too, rather than left unanswered.
			requested
		};

		// Draft-23 (section 3.2) names the Largest Object when the requested range reaches it,
		// and the answer then ends there. A one-group range reaches it only in the group that
		// holds it, read past it.
		let largest = match settled {
			_ if ietf::FetchOk::id(version) == ietf::FetchOk::ID => None,
			FetchSettle::Capped(edge) => Some(Location {
				group: key,
				object: edge - 1,
			}),
			_ => fetch_largest(&track, joined)
				.filter(|largest| largest.group == key && until.is_none_or(|until| largest.object < until)),
		};

		// Capped only where the range ends inside the group: a finished group read to its end
		// has nothing missing.
		let priority = super::priority::to_wire(info.priority);
		// Draft-23 has no End Of Track in the answer: the fetch stream says where the Track
		// or the Group ends, after the last object (section 3.2.2).
		let tail = (ietf::FetchObject::has_group_end(version) && complete)
			.then_some(ietf::FetchObject::EndOfGroup { track: end_of_track });
		let slice = GroupSlice {
			skip,
			until: until.filter(|until| end.is_none_or(|end| *until < end)),
		};
		let last = match FetchGroupWrite::new(group, key, slice, version, priority) {
			Ok(write) => write.ending(tail),
			Err(err) => return self.reject(&err, &err.to_string()),
		};
		let write = FetchRangeWrite::new(&track, range, below, Some(last), version, priority);

		// FETCH_OK through draft-22, never REQUEST_OK: section 5.2 allows exactly one FETCH_OK
		// or REQUEST_ERROR in answer to a FETCH, and REQUEST_OK's own definition lists the
		// other requests it answers without naming this one. Draft-23 reserves FETCH_OK's type
		// and answers with REQUEST_OK (section 9.3), which `FetchOk` encodes as.
		self.state = FetchState::Answer {
			admitted,
			track,
			ok: Some(ietf::FetchOk {
				end_of_track,
				end_location,
				largest,
				properties,
			}),
			start: range.start,
			write,
		};
		Ok(())
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<FetchEnd, Error>> {
		// A FIN only ends the requester's input: a FETCH is cancelled by a reset or STOP_SENDING
		// (draft-18 section 5.2), and a relay proxying one may FIN as soon as it is out.
		let fin_cancels = false;
		loop {
			let stream = &mut self.stream;
			match &mut self.state {
				FetchState::Start { .. } => {
					let FetchState::Start { msg, admission } = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("starting");
					};
					self.start(msg, admission)?;
				}
				FetchState::Admit { admit, gate, .. } => {
					let admitted = ready!(admit.poll(waiter, &self.publisher, stream, gate));
					let FetchState::Admit { gate, request, .. } = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("admitting");
					};
					match admitted {
						Ok(true) => self.admitted(gate, request)?,
						Ok(false) => return Poll::Ready(Ok(FetchEnd::Done)),
						Err(refusal) => self.reject(&refusal.error, &refusal.reason)?,
					}
				}
				FetchState::Resolve { resolve, gate, .. } => {
					if let Some(err) = ready!(poll_gate_refusal(&mut gate.auth, waiter)) {
						self.reject(&err, &err.to_string())?;
						continue;
					}
					let resolved = ready!(resolve.poll(waiter, &self.publisher, stream, gate.selected()));

					let FetchState::Resolve { gate, request, .. } =
						std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("resolving");
					};
					let broadcast = match resolved {
						Ok(Some(broadcast)) => broadcast,
						Ok(None) => return Poll::Ready(Ok(FetchEnd::Done)),
						Err(err) => {
							self.reject(track_failure(&err), &err.to_string())?;
							continue;
						}
					};
					let track = match broadcast.track(&request.track) {
						Ok(track) => track,
						Err(err) => {
							self.reject(track_failure(&err), &err.to_string())?;
							continue;
						}
					};

					// Its own entry in the queue, or its own send group, so it competes with group
					// streams by its priority alone, its request id breaking ties in the queue.
					// Nothing updates a FETCH's priority, and it ranks before the track's info
					// resolves, so the publisher's priority is the unset default.
					let ranking = Ranking {
						queue: self.publisher.priority.clone(),
						group: self
							.publisher
							.session
							.clone()
							.send_group(crate::priority::group(self.priority, 0)),
						request_id: self.request_id,
						priority: kio::Producer::new(self.priority).consume(),
						publisher: 0,
						order: Order::Descending,
					};
					let range = FetchRange {
						start: request.start,
						end: request.end,
					};
					self.state = FetchState::Setup {
						admitted: Admitted::new(gate.auth, None, ranking),
						track,
						range,
						largest_filter: request.largest_filter,
						joined: false,
					};
				}
				FetchState::Join { joining, id, .. } => {
					let joined = ready!(joining.poll(
						waiter,
						&self.publisher,
						stream,
						&mut self.finished,
						&mut self.messages,
						*id
					))?;
					let FetchState::Join {
						fetch_type, auth, id, ..
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("joining");
					};
					let (end, cache, namespace, ranking) = match joined {
						Ok(joined) => joined,
						Err(JoinRefusal::Error(err, reason)) => {
							self.reject(track_failure(&err), reason)?;
							continue;
						}
						Err(JoinRefusal::InvalidJoiningRequestId) => {
							self.refuse(ietf::RequestError {
								error_code: request::INVALID_JOINING_REQUEST_ID,
								reason_phrase: "no such subscription".into(),
								retry_interval: 0,
							})?;
							continue;
						}
					};
					// The cache outlives the subscription, so the fetch holds its own gate rather than
					// trusting the cache.
					let gate = namespace.gate(auth);
					let start = match fetch_type {
						FetchType::RelativeJoining { group_offset: 0, .. } => end.group,
						FetchType::RelativeJoining { .. } => {
							self.reject(
								&Error::Stream(StreamError::NotSupported),
								"joining FETCH reaches before the joined group",
							)?;
							continue;
						}
						FetchType::AbsoluteJoining { group_id, .. } if group_id <= end.group => group_id,
						_ => {
							self.reject(&Error::InvalidRange, "joining group past the subscription")?;
							continue;
						}
					};
					let range = FetchRange {
						start: Location {
							group: start,
							object: 0,
						},
						end,
					};
					self.state = FetchState::Setup {
						admitted: Admitted::new(gate, Some(id), ranking),
						track: cache,
						range,
						largest_filter: None,
						joined: true,
					};
				}
				FetchState::Setup { .. } => {
					let compression = ready!(self.publisher.peer_setup.poll_get(waiter)).flate;
					let FetchState::Setup {
						admitted,
						track,
						range,
						largest_filter,
						joined,
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("waiting on SETUP");
					};
					let prepare = FetchPreparing::new(track, range, largest_filter, joined, self.priority, compression);
					self.state = FetchState::Prepare {
						admitted,
						prepare,
						compression,
						joined,
					};
				}
				FetchState::Prepare { admitted, prepare, .. } => {
					if super::request_stream::poll_cancel(
						stream,
						&mut self.finished,
						&mut self.messages,
						fin_cancels,
						waiter,
					)
					.is_ready()
					{
						return Poll::Ready(Ok(FetchEnd::Done));
					}
					let prepared = 'prepared: {
						if admitted.gate.poll_denied(waiter).is_ready()
							|| admitted.unsubscribed(&self.publisher, waiter)
						{
							let err = Error::Stream(StreamError::Unauthorized);
							let reason = err.to_string();
							break 'prepared Err((err, reason));
						}
						Ok(ready!(prepare.poll(waiter)))
					};
					let FetchState::Prepare {
						admitted,
						compression,
						joined,
						..
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("preparing");
					};
					match prepared {
						Ok((track, Ok(prepared))) => self.answer(admitted, track, prepared, compression, joined)?,
						Ok((_, Err((err, reason)))) | Err((err, reason)) => {
							self.reject(track_failure(&err), &reason)?
						}
					}
				}
				FetchState::Answer { admitted, ok, .. } => {
					let res = 'ok: {
						if admitted.gate.poll_denied(waiter).is_ready()
							|| admitted.unsubscribed(&self.publisher, waiter)
						{
							break 'ok Err(Error::Stream(StreamError::Unauthorized));
						}
						if let Some(ok) = ok.take()
							&& let Err(err) = stream
								.writer
								.buffer_message(ietf::FetchOk::id(self.publisher.version), &ok)
						{
							break 'ok Err(err);
						}
						ready!(stream.writer.poll_flush(waiter))
					};
					let FetchState::Answer {
						admitted,
						track,
						start,
						write,
						..
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("answering");
					};
					if let Err(err) = res {
						return Poll::Ready(Ok(FetchEnd::Abort(err)));
					}
					// FETCH_OK is out and the response owns its group. A resume may
					// already have saved a different head under this request ID.
					if let Some(id) = admitted.subscription
						&& let Some(Some(Joined::Group { end, head, .. })) = self.publisher.joins.lock().get_mut(&id)
						&& end.group == start.group
					{
						*head = None;
					}
					let respond = FetchRespond::new(&self.publisher, &admitted, start, self.request_id, write);
					self.state = FetchState::Respond {
						admitted,
						track,
						respond,
					};
				}
				FetchState::Respond { admitted, respond, .. } => {
					if super::request_stream::poll_cancel(
						stream,
						&mut self.finished,
						&mut self.messages,
						fin_cancels,
						waiter,
					)
					.is_ready()
					{
						// The fetch stream, if open, resets as it drops with the response.
						self.state = FetchState::Done;
						return Poll::Ready(Ok(FetchEnd::Done));
					}
					let res = 'respond: {
						if admitted.gate.poll_denied(waiter).is_ready() {
							break 'respond Err(Error::Stream(StreamError::Unauthorized));
						}
						ready!(respond.poll(waiter))
					};
					let FetchState::Respond { track, .. } = std::mem::replace(&mut self.state, FetchState::Done) else {
						unreachable!("responding");
					};
					return Poll::Ready(Ok(match res {
						// The fetch stream, if open, reset as it dropped with the response. Once
						// FETCH_OK is out, no REQUEST_ERROR can follow it, so the reset is the
						// whole refusal.
						Err(err) => FetchEnd::Abort(err),
						Ok(()) => FetchEnd::Answered(track),
					}));
				}
				FetchState::Reject(deliver) => {
					let res = ready!(deliver.poll(waiter, &mut stream.writer));
					self.state = FetchState::Done;
					return Poll::Ready(res.map(|()| FetchEnd::Done));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				FetchState::Done => panic!("polled after it finished"),
			}
		}
	}
}

/// A FETCH's response on its own stream, ranked as the group it carries, held until the
/// peer acknowledges it.
struct FetchRespond {
	session: Transport,
	version: Version,
	request_id: RequestId,
	/// Taken by the stream once it opens.
	rank: Option<Rank<GroupOf<Transport>>>,
	open: crate::transport::open::Open,
	write: FetchRangeWrite,
	state: FetchRespondState,
}

/// Writes a range's groups in order on its one FETCH stream, reading each from its source
/// only once the one before it is written, and the settled last group after them. Keys
/// between two groups, and at the end of a fill that lost its last, are marked with an End
/// of Range: never produced when the track proves it, else unknown.
struct FetchRangeWrite {
	track: track::Consumer,
	range: FetchRange,
	version: Version,
	priority: u8,
	below: Option<RangeSource>,
	/// The first key the stream has not accounted for.
	next: u64,
	/// The first key `below` does not serve.
	below_end: u64,
	/// The range's last group, written once every group below it is. A fill that lost it has none.
	last: Option<FetchGroupWrite>,
	/// The first key past the range.
	end: u64,
	/// The group being written, or once the range is written, the last.
	current: Option<FetchGroupWrite>,
	/// The group of the stream's prior entry, which the next one's Group ID counts from.
	prior: Option<u64>,
}

impl FetchRangeWrite {
	/// An End of Range's Object ID through the end of its group: the largest a varint spells.
	const WHOLE_GROUP: u64 = (1 << 62) - 1;

	fn new(
		track: &track::Consumer,
		range: FetchRange,
		below: Option<RangeSource>,
		last: Option<FetchGroupWrite>,
		version: Version,
		priority: u8,
	) -> Self {
		Self {
			track: track.clone(),
			range,
			version,
			priority,
			below,
			next: range.start.group,
			below_end: Self::below_end(range, last.as_ref()),
			end: range.end.group.saturating_add(1),
			last,
			current: None,
			prior: None,
		}
	}

	/// The first key of `range` its source does not serve: the settled `last` group, or without
	/// one the end of the range, but never a group the range cuts short, which a source would
	/// serve whole.
	fn below_end(range: FetchRange, last: Option<&FetchGroupWrite>) -> u64 {
		match last {
			Some(last) => last.key,
			None if range.end.object > 0 => range.end.group,
			None => range.end.group.saturating_add(1),
		}
	}

	/// Whether the group being written, or before the first, the last, expired.
	fn poll_stale(&mut self, waiter: &kio::Waiter) -> bool {
		self.current
			.as_mut()
			.or(self.last.as_mut())
			.is_some_and(|write| write.poll_stale(waiter))
	}

	/// Mark the keys from `next` up to group `key` with an End of Range, if any lie between.
	fn mark(
		&mut self,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
		key: u64,
	) -> Result<(), Error> {
		if key <= self.next {
			return Ok(());
		}
		let reason = match key - self.next <= self.track.skipped_below(key) {
			true => ietf::FetchObject::END_OF_NON_EXISTENT_RANGE,
			false => ietf::FetchObject::END_OF_UNKNOWN_RANGE,
		};
		let group = key - 1;
		// Draft-23 spells it against the prior entry (section 11.4.2.1).
		let wire = match self.prior.filter(|_| ietf::FetchObject::has_group_end(self.version)) {
			Some(prior) => group - prior,
			None => group,
		};
		stream.buffer(&ietf::FetchObject::EndOfRange {
			reason,
			group: wire,
			object: Self::WHOLE_GROUP,
		})?;
		self.prior = Some(group);
		self.next = key;
		Ok(())
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		loop {
			if let Some(write) = &mut self.current {
				ready!(write.poll(waiter, stream))?;
				if self.next >= self.end {
					return Poll::Ready(Ok(()));
				}
				// A group that wrote no object leaves the prior entry where it was.
				if write.prior.is_some() {
					self.prior = Some(write.key);
				}
				self.current = None;
			}
			let found = match &mut self.below {
				Some(below) => {
					// Waiting on a group still arriving, a requester that cancels stops the read.
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					ready!(below.poll_next(waiter, self.next, self.below_end))?
				}
				None => None,
			};
			let mut write = match found {
				Some((key, group)) => {
					let slice = GroupSlice {
						skip: self.range.skip(key),
						until: None,
					};
					let tail = ietf::FetchObject::has_group_end(self.version)
						.then_some(ietf::FetchObject::EndOfGroup { track: false });
					self.mark(stream, key)?;
					self.next = key + 1;
					FetchGroupWrite::new(group, key, slice, self.version, self.priority)?.ending(tail)
				}
				None => {
					self.below = None;
					let Some(last) = self.last.take() else {
						self.mark(stream, self.end)?;
						ready!(stream.poll_flush(waiter))?;
						return Poll::Ready(Ok(()));
					};
					self.mark(stream, last.key)?;
					self.next = self.end;
					last
				}
			};
			write.previous_group = self.prior;
			self.current = Some(write);
		}
	}
}

#[kio::machine(self.state: FetchRespondState)]
impl FetchRespond {
	fn new(
		publisher: &Publisher,
		admitted: &Admitted,
		start: Location,
		request_id: RequestId,
		write: FetchRangeWrite,
	) -> Self {
		Self {
			session: publisher.session.clone(),
			version: publisher.version,
			request_id,
			rank: Some(admitted.ranking.rank(start)),
			open: Default::default(),
			write,
			state: FetchRespondState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let uni = wait!(Open => self.session.poll_open_uni(
			&mut self.open,
			waiter,
			self.rank.as_mut().expect("ranked until opened").options(),
		))
		.map_err(|err| self.version.transport_error(err))?;
		let mut writer: Writer<Ranked<crate::transport::boxed::SendStream>, Version> =
			Writer::new(Ranked::new(uni, self.rank.take()), self.version);
		writer.buffer_varint(FetchHeader::TYPE)?;
		writer.buffer(&FetchHeader {
			request_id: self.request_id,
		})?;
		// Parked on flow control, a group gone stale resets its stream rather than pin it.
		let header = wait!(Header => match writer.poll_flush(waiter) {
			Poll::Pending if self.write.poll_stale(waiter) => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			flushed => flushed,
		});
		if let Err(err) = header {
			writer.abort(&err);
			return Poll::Ready(Err(err));
		}
		let body = wait!(Body => self.write.poll(waiter, writer));
		if let Err(err) = body {
			writer.abort(&err);
			return Poll::Ready(Err(err));
		}
		// Settle: the writer keeps the stream, and its rank, until the acknowledgement, or
		// until the group expires with bytes unacknowledged, which resets it. Only the FIN
		// outstanding, it keeps waiting so the reader still sees clean EOF.
		writer.finish()?;
		let settled = wait!(Settle => match writer.poll_close(waiter) {
			Poll::Pending if self.write.poll_stale(waiter) && !writer.acknowledged() => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			closed => closed,
		});
		if let Err(err) = &settled {
			writer.abort(err);
		}
		Poll::Ready(settled)
	}
}

/// Answer a TRACK_STATUS: see [`Publisher::serve_track_status_stream`].
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
enum TrackStatusServe {
	/// Answering on the request stream.
	Open(TrackStatusOpen),
	Reject(super::request_stream::Reject),
	/// The answer is all this stream carries. See [`super::request_stream::Deliver`] for why the
	/// close is not optional.
	Close {
		answered: Answered,
		_track: track::Consumer,
	},
	Done,
}

/// A TRACK_STATUS being answered on its request stream.
struct TrackStatusOpen {
	publisher: Publisher,
	stream: Stream<Transport, Version>,
	namespace: crate::Path,
	track_name: std::borrow::Cow<'static, str>,
	properties_wanted: bool,
	gate: origin::Admission,
	state: TrackStatusState,
}

/// How a [`TrackStatusOpen`] leaves its request stream.
enum TrackStatusEnd {
	/// Deliver the buffered refusal.
	Reject,
	/// Nothing more to say on it.
	Done,
	/// Reset it with the error.
	Abort(Error),
	/// Finish it, the answer read from the track.
	Answered(track::Consumer),
}

enum TrackStatusState {
	Start(Option<super::token::RequestToken>),
	Admit(Admit),
	Resolve(Resolve),
	/// The requester abandoning the request is owed nothing. The track is held until the
	/// request ends.
	Info {
		broadcast: crate::broadcast::Consumer,
		query: kio::Pending<track::Resolving>,
		finished: bool,
		messages: super::request_stream::Messages,
		track: track::Consumer,
	},
	/// The name has no stream track: waiting on its datagram track's info instead, refusing
	/// with the stream track's `missing` should that fail too.
	Datagrams {
		datagrams: crate::datagram::Consumer,
		missing: Error,
		finished: bool,
		messages: super::request_stream::Messages,
	},
	/// Waiting on the peer's SETUP, which says whether it reads compressed tracks.
	Setup {
		info: Result<track::Info, Error>,
		track: track::Consumer,
	},
	/// The answer stays gated until the transport takes it: one parked on stream credit when
	/// the grant narrows is reset rather than delivered.
	Respond {
		/// Taken once buffered.
		properties: Option<ietf::Properties>,
		track: track::Consumer,
	},
	/// Between two steps.
	Done,
}

impl TrackStatusServe {
	fn new(
		publisher: Publisher,
		stream: Stream<Transport, Version>,
		msg: ietf::TrackStatus<'static>,
		gate: origin::Admission,
	) -> Self {
		Self::Open(TrackStatusOpen {
			publisher,
			stream,
			namespace: msg.track_namespace,
			track_name: msg.track_name,
			properties_wanted: msg.properties_wanted,
			gate,
			state: TrackStatusState::Start(msg.authorization_token),
		})
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, TrackStatusServe::Done) {
				TrackStatusServe::Open(mut open) => match open.poll(waiter) {
					Poll::Ready(Ok(TrackStatusEnd::Reject)) => {
						TrackStatusServe::Reject(super::request_stream::Reject::buffered(open.stream, Ok(())))
					}
					Poll::Ready(Ok(TrackStatusEnd::Done)) => return Poll::Ready(Ok(())),
					Poll::Ready(Ok(TrackStatusEnd::Abort(err))) => {
						open.stream.writer.abort(&err);
						return Poll::Ready(Err(err));
					}
					Poll::Ready(Ok(TrackStatusEnd::Answered(track))) => match Answered::new(open.stream) {
						Some(answered) => TrackStatusServe::Close {
							answered,
							_track: track,
						},
						None => return Poll::Ready(Ok(())),
					},
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = TrackStatusServe::Open(open);
						return Poll::Pending;
					}
				},
				TrackStatusServe::Reject(mut reject) => {
					let res = reject.poll(waiter);
					if res.is_pending() {
						*self = TrackStatusServe::Reject(reject);
					}
					return res;
				}
				TrackStatusServe::Close { mut answered, _track } => {
					if answered.closing.poll(waiter).is_pending() {
						*self = TrackStatusServe::Close { answered, _track };
						return Poll::Pending;
					}
					return Poll::Ready(Ok(()));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				TrackStatusServe::Done => panic!("polled after it finished"),
			};
		}
	}
}

impl TrackStatusOpen {
	/// Answer from the name's datagram track once a source that keeps the kinds apart has no
	/// stream track of it, as a SUBSCRIBE is served, or `None` to refuse as `refusal` says.
	fn datagrams(
		&self,
		broadcast: &crate::broadcast::Consumer,
		refusal: &track::Refusal,
		finished: bool,
		messages: super::request_stream::Messages,
	) -> Option<TrackStatusState> {
		// Without datagrams on this session, a SUBSCRIBE could not be served from it either.
		if !refusal.is_absent() || !broadcast.distinguishes_kinds() || self.publisher.session.max_datagram_size() == 0 {
			return None;
		}
		let datagrams = broadcast.datagrams_lookup(&self.track_name).ok()?;
		Some(TrackStatusState::Datagrams {
			datagrams,
			missing: refusal.error().clone(),
			finished,
			messages,
		})
	}

	/// Refuse the TRACK_STATUS with `err`, delivered on the following polls.
	fn reject(&mut self, err: &Error) -> Poll<Result<TrackStatusEnd, Error>> {
		let (kind, reason) = (request::Kind::TrackStatus, err.to_string());
		super::request_stream::buffer_error(&mut self.stream.writer, kind, err, &reason, self.publisher.version)?;
		Poll::Ready(Ok(TrackStatusEnd::Reject))
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<TrackStatusEnd, Error>> {
		// Nothing can follow a TRACK_STATUS, so a FIN only ends the requester's input; a reset or
		// STOP_SENDING withdraws it.
		let fin_cancels = false;
		loop {
			let stream = &mut self.stream;
			match &mut self.state {
				TrackStatusState::Start(token) => {
					if let Some(error) = super::namespace::refusal(&self.namespace, self.publisher.version) {
						stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
						return Poll::Ready(Ok(TrackStatusEnd::Reject));
					}
					let admit = Admit::new(&self.publisher, &self.gate, token.take(), fin_cancels);
					self.state = TrackStatusState::Admit(admit);
				}
				TrackStatusState::Admit(admit) => {
					match ready!(admit.poll(waiter, &self.publisher, stream, &mut self.gate)) {
						Ok(true) => {}
						Ok(false) => return Poll::Ready(Ok(TrackStatusEnd::Done)),
						Err(refusal) => {
							return self.reject(&refusal.error);
						}
					}
					if !self.gate.auth.allows() {
						return self.reject(&Error::Stream(StreamError::Unauthorized));
					}
					let resolve = Resolve::new(self.publisher.session.clone(), self.namespace.clone(), fin_cancels);
					self.state = TrackStatusState::Resolve(resolve);
				}
				TrackStatusState::Resolve(resolve) => {
					if let Some(err) = ready!(poll_gate_refusal(&mut self.gate.auth, waiter)) {
						return self.reject(&err);
					}
					let broadcast = match ready!(resolve.poll(waiter, &self.publisher, stream, self.gate.selected())) {
						Ok(Some(broadcast)) => broadcast,
						Ok(None) => return Poll::Ready(Ok(TrackStatusEnd::Done)),
						Err(err) => {
							return self.reject(track_failure(&err));
						}
					};
					let messages = super::request_stream::Messages::new(self.publisher.session.clone());
					self.state = match broadcast.lookup(&self.track_name, false) {
						Ok(track) => TrackStatusState::Info {
							broadcast,
							query: track.info(),
							finished: false,
							messages,
							track,
						},
						Err(unserved) => match self.datagrams(&broadcast, &unserved.into(), false, messages) {
							Some(state) => state,
							None => return self.reject(track_failure(&unserved.error())),
						},
					};
				}
				TrackStatusState::Info {
					query,
					finished,
					messages,
					..
				} => {
					if super::request_stream::poll_cancel(stream, finished, messages, fin_cancels, waiter).is_ready() {
						return Poll::Ready(Ok(TrackStatusEnd::Done));
					}
					if self.gate.auth.poll_denied(waiter).is_ready() {
						return self.reject(&Error::Stream(StreamError::Unauthorized));
					}
					let info = ready!(query.poll_ok(waiter));
					let refusal = query.refusal();
					let TrackStatusState::Info {
						broadcast,
						finished,
						messages,
						track,
						..
					} = std::mem::replace(&mut self.state, TrackStatusState::Done)
					else {
						unreachable!("querying");
					};
					self.state = match info {
						Err(err) => {
							let refusal = refusal.unwrap_or_else(|| err.clone().into());
							match self.datagrams(&broadcast, &refusal, finished, messages) {
								Some(state) => state,
								None => TrackStatusState::Setup { info: Err(err), track },
							}
						}
						info => TrackStatusState::Setup { info, track },
					};
				}
				TrackStatusState::Datagrams {
					datagrams,
					missing,
					finished,
					messages,
				} => {
					if super::request_stream::poll_cancel(stream, finished, messages, fin_cancels, waiter).is_ready() {
						return Poll::Ready(Ok(TrackStatusEnd::Done));
					}
					if self.gate.auth.poll_denied(waiter).is_ready() {
						return self.reject(&Error::Stream(StreamError::Unauthorized));
					}
					let info = match ready!(datagrams.poll_info(waiter)) {
						Ok(info) => info,
						Err(_) => {
							let missing = missing.clone();
							return self.reject(track_failure(&missing));
						}
					};
					let track = datagram_answer(&self.track_name, &info);
					self.state = TrackStatusState::Setup {
						info: Ok(track.info().clone()),
						track: track.consume(),
					};
				}
				TrackStatusState::Setup { .. } => {
					let negotiated = ready!(self.publisher.peer_setup.poll_get(waiter)).flate;
					let TrackStatusState::Setup { info, track } =
						std::mem::replace(&mut self.state, TrackStatusState::Done)
					else {
						unreachable!("waiting on SETUP");
					};
					let version = self.publisher.version;
					let properties =
						info.and_then(|info| track_properties(&info, self.properties_wanted, version, negotiated));
					match properties {
						Ok(properties) => {
							self.state = TrackStatusState::Respond {
								properties: Some(properties),
								track,
							}
						}
						Err(err) => return self.reject(track_failure(&err)),
					}
				}
				TrackStatusState::Respond { properties, track } => {
					let res = 'respond: {
						if self.gate.auth.poll_denied(waiter).is_ready() {
							break 'respond Err(Error::Stream(StreamError::Unauthorized));
						}
						if let Some(properties) = properties.take() {
							let ok = ietf::TrackStatusOk {
								largest: held_edge(track).largest,
								properties,
							};
							if let Err(err) = stream.writer.buffer_message(ietf::TrackStatusOk::ID, &ok) {
								break 'respond Err(err);
							}
						}
						ready!(stream.writer.poll_flush(waiter))
					};
					if let Err(err) = res {
						return Poll::Ready(Ok(TrackStatusEnd::Abort(err)));
					}
					let TrackStatusState::Respond { track, .. } =
						std::mem::replace(&mut self.state, TrackStatusState::Done)
					else {
						unreachable!("responding");
					};
					return Poll::Ready(Ok(TrackStatusEnd::Answered(track)));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				TrackStatusState::Done => panic!("polled after it finished"),
			}
		}
	}
}

/// An advertisement [`Publisher::sync_namespace`] decided on, waiting for a stream of its own.
struct Advertise {
	suffix: crate::Path,
	path: crate::Path,
	advert: Advert,
	auth: Option<crate::auth::Credential>,
	/// Whether the peer should hold the namespace.
	wanted: bool,
}

/// Open a stream for one advertisement, or `None` if it did not get the peer's stream credit
/// and take its header in time.
///
/// The announce loop is single-threaded over origin updates, so an open that parks forever
/// parks everything, including the unannounces that release the streams the peer is waiting
/// on us to retire. Giving up instead keeps the loop moving.
///
/// An advertisement that gave up comes back on the retry timer: it is our own state the peer
/// should hold, and credit returning raises no signal the loop could wait on.
struct Opening {
	advertise: Advertise,
	open: crate::transport::open::Open,
	timeout: crate::clock::Deadline,
}

impl Opening {
	fn new(publisher: &Publisher, advertise: Advertise) -> Self {
		Self {
			advertise,
			open: Default::default(),
			timeout: crate::clock::Deadline::after(&publisher.runtime, ADVERTISE_TIMEOUT),
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
	) -> Poll<Result<Option<Stream<Transport, Version>>, Error>> {
		if let Poll::Ready(res) = Stream::poll_open(&publisher.session, &mut self.open, publisher.version, waiter) {
			return Poll::Ready(res.map(|stream| Some(stream.with_stats(publisher.origin.stats()))));
		}
		if self.timeout.poll(waiter).is_ready() {
			return Poll::Ready(Ok(None));
		}
		Poll::Pending
	}
}

/// A step of an announce loop's event left for the loop to finish, in order, before it reads
/// the next event.
enum NamespaceWork {
	/// Reconcile one route (un)announce, through [`Publisher::apply_update`].
	Apply(crate::announce::Announce, bool),
	/// Bring one namespace in line, through [`Publisher::sync_namespace`].
	Sync(crate::Path),
}

/// The grant and routes used to compute NAMESPACE_COUNT before flushing REQUEST_OK.
struct CountedNamespaces {
	permit: crate::auth::Permit,
	epoch: u64,
	routes: Vec<crate::announce::Announce>,
}

/// Forward origin (un)announces to the peer until the loop ends, leaving a token still being
/// verified in the [`Namespaces`] it runs over: [`NamespaceLoop`]'s body.
struct ForwardNamespaces {
	announced: crate::origin::Routes,
	prefix: crate::Path,
	/// The routes counted before the loop started, applied ahead of any change.
	initial: Option<CountedNamespaces>,
	finished: bool,
	/// Registered on the first poll, as the loop starts.
	withdrawing: Option<crate::session::Withdrawing>,
	/// When to re-offer whatever the peer should hold and doesn't, and how long to wait the
	/// next time that fails. Jittered so a relay's namespaces don't all come back on the same
	/// tick.
	retry: crate::clock::Deadline,
	retry_at: Option<crate::clock::Instant>,
	retry_delay: Duration,
	/// When the earliest update in flight gives up on its answer.
	answer_by: crate::clock::Deadline,
	/// A peer streaming REQUEST_UPDATEs must not hold the session's other tasks.
	budget: kio::coop::Budget,
	/// Whether this turn already yielded to the budget and armed the retry.
	yielded: bool,
	/// What the last event left to do.
	work: VecDeque<NamespaceWork>,
	/// The advertisement waiting on its stream, which holds up the work behind it.
	opening: Option<Opening>,
	state: ForwardState,
}

enum ForwardState {
	Start,
	/// Waiting on the peer's SETUP, which says which extensions an advertisement carries.
	Setup,
	/// Keep at most one counted name buffered so a stalled write can recheck its grant.
	Counted {
		routes: std::vec::IntoIter<crate::announce::Announce>,
		pending: Option<crate::Path>,
	},
	/// Streaming updates (origin route (un)announces), until the peer closes its side.
	Run,
	/// The origin is gone and everything is withdrawn: finish the stream and wait for
	/// delivery, once a verification still holding the request's credit lets go of it.
	Drain,
	/// Ending the request with what is buffered on its stream, waiting for the peer to
	/// acknowledge it.
	Finish {
		finished: bool,
	},
}

impl ForwardNamespaces {
	fn new(
		publisher: &Publisher,
		announced: crate::origin::Routes,
		prefix: crate::Path,
		initial: Option<CountedNamespaces>,
	) -> Self {
		Self {
			announced,
			prefix,
			initial,
			finished: false,
			withdrawing: None,
			retry: crate::clock::Deadline::new(&publisher.runtime),
			retry_at: None,
			retry_delay: RETRY_BASE,
			answer_by: crate::clock::Deadline::new(&publisher.runtime),
			budget: kio::coop::Budget::new(32),
			yielded: false,
			work: VecDeque::new(),
			opening: None,
			state: ForwardState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter, publisher: &Publisher, ns: &mut Namespaces) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				ForwardState::Start => {
					self.withdrawing = Some(publisher.withdrawal.register());
					if publisher.withdrawal.poll(&kio::Waiter::noop()).is_ready() {
						return Poll::Ready(Ok(()));
					}
					self.state = ForwardState::Setup;
				}
				ForwardState::Setup => {
					ready!(publisher.peer_setup.poll_get(waiter));
					if let Some(initial) = self.initial.take() {
						// A wider grant is a live update after the counted batch. Keep its old
						// epoch so poll_event reconciles even the routes we skipped.
						ns.permit = initial.permit;
						ns.epoch = initial.epoch;
						self.state = ForwardState::Counted {
							routes: initial.routes.into_iter(),
							pending: None,
						};
					} else {
						(ns.permit, ns.epoch) = publisher.permit_now(ns.gate.as_ref());
						self.state = ForwardState::Run;
					}
				}
				ForwardState::Counted { routes, pending } => {
					if let Some(path) = pending {
						// Skipping a revoked name would leave the peer waiting for the advertised count.
						if !publisher.permit_now(ns.gate.as_ref()).0.matches(path.as_str()) {
							return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
						}
						ready!(ns.target.stream().expect("inline count").writer.poll_flush(waiter))?;
						*pending = None;
					}
					let Some(update) = routes.next() else {
						self.state = ForwardState::Run;
						continue;
					};
					let path = self.prefix.rejoin(&update.prefix);
					publisher.apply_update(ns, &self.prefix, update, true)?;
					if !ns.target.stream().expect("inline count").writer.is_flushed() {
						*pending = Some(path);
					}
				}
				ForwardState::Run => {
					if let Some(res) = ready!(self.poll_run(waiter, publisher, ns))? {
						return Poll::Ready(self.end(publisher, ns, res));
					}
				}
				ForwardState::Drain => {
					if ns.target.stream().is_none() {
						return Poll::Ready(Ok(()));
					}
					self.state = ForwardState::Finish { finished: false };
				}
				ForwardState::Finish { finished } => {
					let stream = ns.target.stream().expect("finishing a stream");
					ready!(stream.writer.poll_flush(waiter))?;
					if !*finished {
						// Dropping a finished writer resets it, which could discard what it carries.
						stream.writer.finish()?;
						*finished = true;
					}
					let res = ready!(stream.writer.poll_closed(waiter));
					return Poll::Ready(self.end(publisher, ns, res));
				}
			}
		}
	}

	/// This loop's advertisements die with it.
	fn end(&mut self, publisher: &Publisher, ns: &mut Namespaces, res: Result<(), Error>) -> Result<(), Error> {
		publisher.withdraw_requests(&mut ns.target, &mut ns.requests, &mut ns.watched);
		res
	}

	/// Make the advertisement `sync` left, if any, before anything after it.
	fn advertise(&mut self, publisher: &Publisher, advertise: Option<Advertise>) {
		if let Some(advertise) = advertise {
			self.opening = Some(Opening::new(publisher, advertise));
		}
	}

	/// Run the loop until an event ends it, ready with how; a state change to finish the
	/// request is ready with `None`.
	fn poll_run(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		ns: &mut Namespaces,
	) -> Poll<Result<Option<Result<(), Error>>, Error>> {
		loop {
			if let Some(opening) = &mut self.opening {
				let stream = ready!(opening.poll(waiter, publisher))?;
				let Opening { advertise, .. } = self.opening.take().expect("opening");
				publisher.advertised(ns, advertise, stream)?;
				continue;
			}
			if let Some(work) = self.work.pop_front() {
				let advertise = match work {
					NamespaceWork::Apply(update, active) => publisher.apply_update(ns, &self.prefix, update, active)?,
					NamespaceWork::Sync(suffix) => {
						let path = self.prefix.rejoin(&suffix);
						publisher.sync_namespace(ns, &suffix, &path)?
					}
				};
				self.advertise(publisher, advertise);
				continue;
			}
			// What the last event wrote inline goes out before anything else happens.
			if let Some(stream) = ns.target.stream() {
				ready!(stream.writer.poll_flush(waiter))?;
			}

			if !self.yielded {
				ready!(self.budget.poll_yield(waiter));
				self.yielded = true;
				let now = publisher.runtime.now();
				let ready = (ns.watched.values())
					.filter(|watch| watch.deferred)
					.filter_map(|watch| watch.refused.offerable_at(now))
					.min();
				match ready {
					// The backoff is armed on the edge, so a turn that changes nothing else
					// doesn't push it out forever. Nothing goes out before the earliest wait a
					// refusal named, so the sweep waits for that rather than waking for nothing
					// and overshooting it by a doubled backoff.
					Some(ready) => {
						let backoff = *self
							.retry_at
							.get_or_insert_with(|| now.saturating_add(jitter(self.retry_delay)));
						self.retry.set(Some(backoff.max(ready)));
					}
					None => {
						self.retry_at = None;
						self.retry_delay = RETRY_BASE;
						self.retry.set(None);
					}
				}
				let rerooted = publisher.prune_updates(ns, &self.prefix);
				if !rerooted.is_empty() {
					self.work.extend(rerooted.into_iter().map(NamespaceWork::Sync));
					continue;
				}
			}

			let event = ready!(self.poll_event(waiter, publisher, ns));
			self.yielded = false;
			if let Some(end) = self.handle(publisher, ns, event)? {
				return Poll::Ready(Ok(Some(end)));
			}
			if !matches!(self.state, ForwardState::Run) {
				return Poll::Ready(Ok(None));
			}
		}
	}

	fn poll_event(&mut self, waiter: &kio::Waiter, publisher: &Publisher, ns: &mut Namespaces) -> Poll<NamespaceEvent> {
		let Namespaces {
			target,
			requests,
			inflight,
			woken,
			updates,
			epoch,
			gate,
			..
		} = ns;
		if publisher.withdrawal.poll(waiter).is_ready() {
			return Poll::Ready(NamespaceEvent::Update(None));
		}
		// A grant change applies before the next update, so a namespace it no longer covers is
		// withdrawn rather than re-sent.
		let permit = match gate {
			Some(gate) => gate.poll_permit(epoch, waiter),
			None => publisher
				.auth
				.poll_permit(crate::auth::Direction::Publish, epoch, waiter),
		};
		if let Poll::Ready(permit) = permit {
			return Poll::Ready(NamespaceEvent::Regrant(permit));
		}
		if let Poll::Ready(event) = target.poll_event(&mut self.finished, publisher.version, waiter) {
			return Poll::Ready(event);
		}
		// Advertisements and updates flush and read on their own streams, so none holds up the
		// withdrawals behind it.
		let now = publisher.runtime.now();
		if let Poll::Ready((suffix, answer)) = Publisher::poll_answer(requests, inflight, woken, now, waiter) {
			return Poll::Ready(NamespaceEvent::Answered(suffix, answer));
		}
		// The front is now the earliest update still waiting.
		self.answer_by.set(inflight.front().map(|(deadline, _)| *deadline));
		let _ = self.answer_by.poll(waiter);
		if !updates.is_empty() {
			return Poll::Ready(NamespaceEvent::Renew(publisher.control.next_request_id()));
		}
		if let Poll::Ready(next) = self.announced.poll_next(waiter) {
			return Poll::Ready(NamespaceEvent::Update(next.map(|event| match event {
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::Start | crate::origin::RouteKind::Update,
					announce: update,
				} => (update, true, false),
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::Restart,
					announce: update,
				} => (update, true, true),
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
					announce: update,
				} => (update, false, false),
			})));
		}
		if self.retry.poll(waiter).is_ready() {
			return Poll::Ready(NamespaceEvent::Retry);
		}
		Poll::Pending
	}

	/// Apply one event: `Some` with how the loop ends, or `None` to carry on, perhaps in a
	/// state that ends it.
	fn handle(
		&mut self,
		publisher: &Publisher,
		ns: &mut Namespaces,
		event: NamespaceEvent,
	) -> Result<Option<Result<(), Error>>, Error> {
		let version = publisher.version;
		match event {
			// Only a solicited loop has a stream to close, and its request task closes the
			// session over a protocol violation.
			NamespaceEvent::Closed(res) => return Ok(Some(res)),
			NamespaceEvent::Request(mut update) => {
				if let Err(err) = publisher.control.accept(update.request_id) {
					if matches!(err, Error::GoingAway) {
						update.refused = Some(err);
					} else {
						publisher.session.clone().close(
							super::error::to_session_code(&crate::SessionError::from(&err)),
							"invalid request ID",
						);
						return Ok(Some(Err(err)));
					}
				}
				let refusal = update
					.refused
					.map(|error| {
						let kind = request::Kind::SubscribeNamespace;
						ietf::RequestError::refuse(&error, kind, "namespace update refused", version)
					})
					.or_else(|| {
						update
							.prefix
							.as_ref()
							.and_then(|prefix| super::namespace::refusal(prefix, version))
					});
				if let Some(error) = refusal {
					let stream = ns.target.stream().expect("update has a stream");
					stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
					self.state = ForwardState::Finish { finished: false };
					return Ok(None);
				}
				// A session token only adds to the scope, which filters discovery, so the update is
				// answered without its verdict.
				if let Some(token) = update.authorization_token {
					ns.gate.as_ref().expect("update has a gate").renew(token.0);
				}
				if publisher.rescope(ns, &mut self.prefix, &mut self.announced, update.prefix)? {
					self.retry_at = None;
					self.retry_delay = RETRY_BASE;
				}
			}
			NamespaceEvent::Retry => {
				self.retry_at = None;
				self.retry_delay = (self.retry_delay * 2).min(RETRY_MAX);

				// A minimum wait the peer named is enforced by `sync_namespace`, which every
				// path goes through, so a namespace still inside one simply makes no offer this
				// turn.
				self.work.extend(
					ns.watched
						.iter()
						.filter(|(_, watch)| watch.deferred)
						.map(|(suffix, _)| NamespaceWork::Sync(suffix.clone())),
				);
			}
			NamespaceEvent::Regrant(permit) => {
				ns.permit = permit;
				self.work
					.extend(ns.watched.keys().map(|suffix| NamespaceWork::Sync(suffix.clone())));
			}
			NamespaceEvent::Renew(request_id) => publisher.send_update(ns, &self.prefix, request_id)?,
			NamespaceEvent::Answered(suffix, answer) => {
				let advertise = publisher.answered(ns, &self.prefix, suffix, answer)?;
				self.advertise(publisher, advertise);
			}
			NamespaceEvent::Update(None) => {
				// The origin is gone: withdraw everything, then finish the stream and wait for
				// delivery.
				publisher.withdraw_requests(&mut ns.target, &mut ns.requests, &mut ns.watched);
				self.state = ForwardState::Drain;
			}
			NamespaceEvent::Update(Some((update, active, restart))) => {
				// moq-transport has no restart: the peer sees the namespace end and start
				// again, and resubscribes.
				if restart {
					self.work.push_back(NamespaceWork::Apply(update.clone(), false));
				}
				self.work.push_back(NamespaceWork::Apply(update, active));
			}
		}
		Ok(None)
	}
}

/// Forward origin (un)announces to the peer until the loop ends.
///
/// Shared by both announce paths: they differ in where the advertisements go ([`Target`]) and
/// where the origin is rooted (`prefix`, empty when nothing asked for a subset).
struct NamespaceLoop {
	ns: Namespaces,
	/// `None` once the loop ended.
	forward: Option<ForwardNamespaces>,
	/// How the loop ended, until any verification lets go of the request.
	ended: Option<Result<(), Error>>,
}

impl NamespaceLoop {
	fn new(
		publisher: &Publisher,
		announced: crate::origin::Routes,
		prefix: crate::Path,
		ns: Namespaces,
		initial: Option<CountedNamespaces>,
	) -> Self {
		Self {
			ns,
			forward: Some(ForwardNamespaces::new(publisher, announced, prefix, initial)),
			ended: None,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter, publisher: &Publisher) -> Poll<Result<(), Error>> {
		if let Some(forward) = &mut self.forward {
			let res = ready!(forward.poll(waiter, publisher, &mut self.ns));
			self.forward = None;
			self.ended = Some(res);
		}
		Poll::Ready(self.ended.take().expect("polled after it finished"))
	}
}

/// Advertise every namespace we can, without waiting to be asked.
///
/// moq-transport itself says nothing about which of the two discovery messages a peer
/// expects, and the peers that never send SUBSCRIBE_NAMESPACE are exactly the ones
/// expecting a publisher to announce itself, so the default has to be to announce. A
/// peer that would rather ask says so with the MoQ Solicit extension
/// ([`solicit`](super::solicit)),
/// and then this loop does nothing.
/// [`Publisher::serve_subscribe_namespace_stream`] also carries every
/// match, so a peer that did not ask hears each namespace both ways. A NAMESPACE is
/// discovery only, not a second route.
pub(super) struct PublishNamespaces {
	publisher: Publisher,
	/// Started once the peer's SETUP says to advertise unasked.
	run: Option<NamespaceLoop>,
}

impl PublishNamespaces {
	pub(super) fn new(publisher: Publisher) -> Self {
		Self { publisher, run: None }
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(run) = &mut self.run {
			return run.poll(waiter, &self.publisher);
		}
		if ready!(self.publisher.poll_requires_solicitation(waiter)) {
			return Poll::Ready(Ok(()));
		}

		// The cluster extension changes what an advertisement carries, so nothing can be
		// sent until the peer's SETUP says whether it speaks it.
		let peer = ready!(self.publisher.poll_peer(waiter));
		let hidden = ready!(self.publisher.peer_setup.poll_get(waiter)).hidden;

		// Split horizon, as the solicited loop applies it: never advertise a route back
		// to the peer it came from.
		let origin = self
			.publisher
			.advertising(self.publisher.origin.clone(), &peer)
			.discovery(!hidden || self.publisher.origin.includes_hidden());

		let ns = Namespaces::new(peer, Target::Requests);
		let run = NamespaceLoop::new(&self.publisher, origin.routes(), crate::Path::empty(), ns, None);
		self.run.insert(run).poll(waiter, &self.publisher)
	}
}

/// Handle a SUBSCRIBE_NAMESPACE on its bidi stream.
///
/// All the announce state is local to this task (mirroring `lite::Publisher`'s announce
/// handling): whatever this subscription advertised is withdrawn when its stream ends. Every
/// match is a NAMESPACE on this stream, whatever the peer's SETUP said.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
enum NamespaceServe {
	/// Answering the request on its stream.
	Open(NamespaceOpen),
	/// Running the announce loop, whose [`Target`] carries the stream and which holds the
	/// gate.
	Run {
		publisher: Publisher,
		run: Box<NamespaceLoop>,
	},
	Done,
}

/// A SUBSCRIBE_NAMESPACE being answered on its request stream.
struct NamespaceOpen {
	publisher: Publisher,
	stream: Stream<Transport, Version>,
	prefix: crate::Path,
	/// Whether the requester asked for hidden namespaces too.
	wants_hidden: bool,
	/// The request's gate, filtering discovery by the scope.
	gate: crate::auth::Gate,
	state: NamespaceServeState,
}

/// What the announce loop starts from once the request is acknowledged.
struct Acknowledged {
	peer: cluster::Peer,
	hidden: bool,
	announced: crate::origin::Routes,
	initial: Option<CountedNamespaces>,
}

enum NamespaceServeState {
	Start(Option<super::token::RequestToken>),
	/// The extension changes what an advertisement carries, so nothing can be sent until the
	/// peer's SETUP says whether it speaks it. The same SETUP says whether the OK counts what
	/// it sends first (MoQ Active Count).
	Setup,
	/// The acknowledgement, sent only while the token is live, even behind stream credit.
	Ok {
		peer: cluster::Peer,
		hidden: bool,
		// Boxed: the routes cursor dwarfs every other state.
		announced: Box<crate::origin::Routes>,
		initial: Option<CountedNamespaces>,
		/// Taken once buffered.
		ok: Option<ietf::RequestOk>,
	},
	Reject(super::request_stream::Deliver),
	/// Between two steps.
	Done,
}

impl NamespaceServe {
	fn new(
		publisher: Publisher,
		stream: Stream<Transport, Version>,
		msg: ietf::SubscribeNamespace,
		gate: crate::auth::Gate,
	) -> Self {
		Self::Open(NamespaceOpen {
			publisher,
			stream,
			prefix: msg.namespace,
			wants_hidden: msg.hidden,
			gate,
			state: NamespaceServeState::Start(msg.authorization_token),
		})
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, NamespaceServe::Done) {
				NamespaceServe::Open(mut open) => match open.poll(waiter) {
					Poll::Ready(Ok(Some(acked))) => {
						let Acknowledged {
							peer,
							hidden,
							announced,
							initial,
						} = acked;
						let NamespaceOpen {
							publisher,
							stream,
							prefix,
							gate,
							..
						} = open;
						let mut ns = Namespaces::new(peer, Target::Inline(Box::new(stream)));
						ns.gate = Some(gate);
						ns.hidden = hidden;
						let run = Box::new(NamespaceLoop::new(&publisher, announced, prefix, ns, initial));
						NamespaceServe::Run { publisher, run }
					}
					Poll::Ready(res) => return Poll::Ready(res.map(drop)),
					Poll::Pending => {
						*self = NamespaceServe::Open(open);
						return Poll::Pending;
					}
				},
				NamespaceServe::Run { publisher, mut run } => {
					let res = run.poll(waiter, &publisher);
					*self = NamespaceServe::Run { publisher, run };
					return res;
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				NamespaceServe::Done => panic!("polled after it finished"),
			};
		}
	}
}

impl NamespaceOpen {
	/// MoQ Active Count: take what is advertised now, so the OK can say how many NAMESPACE
	/// messages carry it. They go out first, ahead of any change.
	fn count(&mut self, peer: cluster::Peer, hidden: bool, mut announced: crate::origin::Routes) {
		let (permit, epoch) = self.publisher.permit_now(Some(&self.gate));
		let routes = Publisher::snapshot(&mut announced);
		let count = routes
			.iter()
			.filter(|update| permit.matches(self.prefix.rejoin(&update.prefix).as_str()))
			.filter(|update| self.publisher.select(&update.route, &peer).wanted())
			.count();
		self.state = NamespaceServeState::Ok {
			peer,
			hidden,
			announced: Box::new(announced),
			initial: Some(CountedNamespaces { permit, epoch, routes }),
			ok: Some(ietf::RequestOk {
				largest: None,
				active: Some(count as u64),
			}),
		};
	}

	/// Ready once the request is acknowledged, with what the announce loop starts from, or
	/// `None` once it ended without one.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Acknowledged>, Error>> {
		loop {
			let stream = &mut self.stream;
			let gate = &mut self.gate;
			match &mut self.state {
				NamespaceServeState::Start(token) => {
					if let Some(error) = super::namespace::refusal(&self.prefix, self.publisher.version) {
						stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
						self.state = NamespaceServeState::Reject(super::request_stream::Deliver::new());
						continue;
					}
					// Discovery is filtered by the scope rather than refused, so it goes on whatever
					// its token's verdict, and a grant widens what it shows.
					if let Some(token) = token.take() {
						gate.renew(token.0);
					}
					tracing::debug!(prefix = %crate::path::Rooted(self.publisher.origin.root(), &self.prefix), "subscribe_namespace stream");
					self.state = NamespaceServeState::Setup;
				}
				NamespaceServeState::Setup => {
					let peer = ready!(self.publisher.poll_peer(waiter));
					let declared = ready!(self.publisher.peer_setup.poll_get(waiter));
					let publisher = &self.publisher;
					let prefix = &self.prefix;

					// A prefix outside our scope (empty origin, or a token that doesn't grant it)
					// just means we have nothing to announce; respond with an empty set rather
					// than erroring, which would look fatal to the peer.
					// The wire prefix decodes as a literal path, scoped as its whole subtree; a
					// prefix no grant can spell (holding a `*`) reaches nothing.
					// The cursor is rooted at the prefix so every update arrives named as its
					// wire suffix, a route covering the prefix included: that one presents at
					// the root, as the empty suffix.
					let origin = publisher
						.origin
						.scope(prefix, &crate::Prefixes::all())
						.unwrap_or_else(|_| publisher.origin.empty());

					// Register the split-horizon peer on the announce cursor too. The origin
					// model uses this exposure to park a reflected copy before it can replace
					// the source we are currently advertising to that peer.
					let origin = publisher.advertising(origin, &peer);

					// Peers that declared MoQ Hidden filter namespaces unless they opted in. A
					// publish origin that already opted in (the caller's choice for this peer)
					// keeps them.
					let hidden = !declared.hidden || self.wants_hidden || publisher.origin.includes_hidden();
					let origin = origin.discovery(hidden);

					// A NAMESPACE is discovery, not a route, so a peer that also hears the
					// unsolicited PUBLISH_NAMESPACE still gets the match here.
					let announced = origin.routes();

					match declared.active_count {
						true => self.count(peer, hidden, announced),
						false => {
							self.state = NamespaceServeState::Ok {
								peer,
								hidden,
								announced: Box::new(announced),
								initial: None,
								ok: Some(ietf::RequestOk {
									largest: None,
									active: None,
								}),
							}
						}
					}
				}
				NamespaceServeState::Ok { ok, .. } => {
					if let Some(ok) = ok.take() {
						stream.writer.buffer_message(ietf::RequestOk::ID, &ok)?;
					}
					ready!(stream.writer.poll_flush(waiter))?;
					let NamespaceServeState::Ok {
						peer,
						hidden,
						announced,
						initial,
						..
					} = std::mem::replace(&mut self.state, NamespaceServeState::Done)
					else {
						unreachable!("acknowledging");
					};
					return Poll::Ready(Ok(Some(Acknowledged {
						peer,
						hidden,
						announced: *announced,
						initial,
					})));
				}
				NamespaceServeState::Reject(deliver) => {
					let res = ready!(deliver.poll(waiter, &mut stream.writer));
					self.state = NamespaceServeState::Done;
					return Poll::Ready(res.map(|()| None));
				}

				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				NamespaceServeState::Done => panic!("polled after it finished"),
			}
		}
	}
}

/// Serves a track's groups, one machine per group. One at a time waits for stream credit;
/// the rest wait in the cache, so what a peer withholding credit makes this hold is bounded
/// by the credit it grants, not by how long it withholds it.
struct TrackServe {
	datagrams: Option<DatagramForward>,
	datagram_track: Option<track::Producer>,
	session: Transport,
	request_id: RequestId,
	version: Version,
	range: ServeRange,
	requested: ServeRange,
	/// The live cursor's lowest group, which only a widening filter lowers.
	floor: u64,
	/// The live join it asks for, `None` once an absolute filter names its start.
	join: Option<LiveJoin>,
	filled: Option<Filled>,
	/// Active group streams also observe narrowing, even while waiting for another frame.
	bounds: kio::Producer<ServeRange>,
	filter: Filter,
	/// The one group waiting for stream credit. The cursor hands out no other meanwhile, so
	/// the backlog stays in the cache, which bills, ages, and evicts it, and the cursor's
	/// budget skips whatever went stale.
	opening: Option<GroupServe>,
	tail: Option<Box<FillTail>>,
	/// The stream serving the highest group, where a widening fill's tail resumes.
	live: Option<LiveGroup>,
	/// The last object a draft-18 joining FETCH carries of the Largest group this subscription
	/// joined: no range serves that FETCH's objects here, even once an update widens the range
	/// below the join. Draft-22 replaced joining FETCH with subscription fills.
	joined: Option<Location>,
	/// The groups with a stream, serving or awaiting the acknowledgement of their FIN.
	children: kio::Tasks<GroupServe>,
	/// Drop the writers first so their final ACK polls precede the viewer's closing lag sample.
	track: track::Subscriber,
	/// The subscriber priority, which every group stream follows while it is open.
	priority: kio::Producer<i8>,
	/// Where the group streams are ranked: the subscription's send group, or the session's
	/// queue once [`Self::ranked`] on a transport without groups.
	ranking: Ranking<GroupOf<Transport>>,
	phase: ServePhase,
	/// Group streams opened, shared with the group machines.
	opened: Arc<AtomicU64>,
	terminal: Arc<Terminal>,
	compression: bool,
	/// Whether this subscription delivers moq-timestamp Object IDs: the track declares a
	/// timescale. They never depend on whether the request asked for track properties, so an
	/// Object ID names one frame.
	timed: bool,
	/// A track that always has another group ready still lets the session's other tasks run.
	budget: kio::coop::Budget,
	/// Whether the track advertised DYNAMIC_GROUPS, which an update's NEW_GROUP_REQUEST
	/// needs.
	dynamic: bool,
}

/// Where serving a track's groups stands. Only [`TrackServe`] holds it, so an update that
/// widens a drained range serves again on the next poll.
enum ServePhase {
	/// Handing out groups as they arrive.
	Serving,
	/// The groups ran out, so the group machines in flight drain, then FIN. Holds the track's
	/// exclusive end when the track finishing is what ran them out, or the error that ends the
	/// subscription when it finished owing history it could not recover. Entered only once no
	/// group waits to open and no fill tail is owed.
	Draining(Result<Option<track::Position>, Error>),
	/// Reading the track failed, which ends the subscription.
	Failed(Error),
}

/// Forwards a broadcast's datagram track; dropped once that track ends or fails.
struct DatagramForward {
	consumer: crate::datagram::Consumer,
	/// Counts each datagram the transport takes, under the session's current tier.
	stats: crate::stats::Scope,
	/// The datagram track's priority, once its info resolved.
	publisher: Option<i8>,
	demand: bool,
}

impl TrackServe {
	fn new(
		session: Transport,
		mut track: track::Subscriber,
		request_id: RequestId,
		version: Version,
		range: ServeRange,
	) -> Self {
		let floor = match range.start {
			Some(start) => start.group,
			None => track
				.latest_key()
				.max(track.peek_largest().map(|largest| largest.group))
				.unwrap_or(0),
		};
		let end = range.end.map_or(Bound::Unbounded, |end| Bound::Included(end.group));
		let track = track.with_range((Bound::Included(floor), end));
		let dynamic = track.info().refresh.enabled();
		let timed = track.info().timescale.is_some();
		let priority = kio::Producer::new(track.subscription().policy().priority);
		let publisher = track.info().priority;
		let session = session;
		let ranking = Ranking {
			queue: PriorityQueue::default(),
			group: session.send_group(crate::priority::group(
				track.subscription().policy().priority,
				publisher,
			)),
			request_id,
			priority: priority.consume(),
			publisher,
			order: track.subscription().policy().order,
		};

		Self {
			datagrams: None,
			datagram_track: None,
			compression: false,
			session,
			request_id,
			version,
			range,
			requested: range,
			floor,
			join: None,
			track,
			filled: None,
			bounds: kio::Producer::new(range),
			filter: Filter::Unfiltered,
			opening: None,
			tail: None,
			live: None,
			joined: None,
			children: kio::Tasks::new(),
			priority,
			ranking,
			phase: ServePhase::Serving,
			opened: Default::default(),
			terminal: Default::default(),
			timed,
			budget: kio::coop::Budget::new(32),
			dynamic,
		}
	}

	/// Also forward `datagrams` as OBJECT_DATAGRAM with object ID 0.
	fn with_datagrams(mut self, mut datagrams: crate::datagram::Consumer, demand: bool) -> Self {
		if demand {
			datagrams.set_priority(self.track.subscription().policy().priority);
		}
		let stats = datagrams.delegate();
		self.datagrams = Some(DatagramForward {
			stats,
			consumer: datagrams,
			demand,
			publisher: None,
		});
		self
	}

	fn compression(mut self, negotiated: bool) -> Self {
		self.compression = negotiated && self.track.info().compressed();
		self
	}

	/// Rank this subscription's group streams in `queue`, shared with the session's other
	/// subscriptions. Without it they are only ranked against each other.
	fn ranked(mut self, queue: PriorityQueue) -> Self {
		self.ranking.queue = queue;
		self
	}

	/// Replace the requested range and keep its filled head separate from the live tail.
	fn update_range(&mut self, update: &super::request_stream::Update) -> Result<Option<SubscriptionFill>, Error> {
		let cache = self.track.consume();
		let edge = live_edge(&cache);
		let previous = self.requested;
		if let Some(filter) = update.filter {
			self.filter = filter;
			// Unfiltered on an update widens back to zero. A fresh live join here
			// would discard history before an empty relay can request its fill.
			self.requested = match filter {
				Filter::Unfiltered if Filter::is_draft20(self.version) => ServeRange {
					start: Some(Location { group: 0, object: 0 }),
					end: None,
				},
				_ => filter_range(filter, edge)?,
			};
		}
		let mut range = self.requested;
		if let Ok(mut bounds) = self.bounds.write() {
			*bounds = range;
		}
		let mut subscription = self.track.subscription();
		// Only a new filter moves the request: the edge an old one resolved against has moved.
		if update.filter.is_some() {
			let knows_edge = self.track.knows_edge(&kio::Waiter::noop());
			self.join = range.request(&mut subscription, self.filter, edge, knows_edge, self.join);
		}
		self.track.update(subscription)?;
		let fill = update.fill.map(|fill| fill_range(fill, self.filter, edge));
		// Below its floor the live cursor already passed every group or never owned it, so
		// only a filter reaching outside the previous range lowers it: a fill-only or
		// narrowing update would hand those groups out a second time.
		let keep_floor = update.filter.is_none() || previous.contains(range);
		if !keep_floor {
			self.filled = None;
		}
		let options = group::Fetch {
			priority: self.track.subscription().policy().priority,
			..Default::default()
		};
		let tail = |start: Location| {
			Box::new(FillTail {
				start,
				fetch: cache.fetch_group(start.group, options).into_inner(),
			})
		};
		if let Some(next) = range.fill_tail(fill, edge) {
			// A stream still serving this group from the fill's edge keeps what it covers, so
			// the tail resumes where that stream stops and nothing goes out twice.
			let live = self.live.as_ref().filter(|live| {
				live.key == next.group
					&& live.slice.skip <= next.object
					&& live.fate.get() != Some(&Fate::Retired)
					&& !range.excludes(live.key, live.slice)
			});
			let start = match live {
				Some(live) => live.slice.until.map(|until| Location {
					group: next.group,
					object: next.object.max(until),
				}),
				None => Some(next),
			};
			let start = start.filter(|start| range.reaches(*start));
			self.filled = match (start, live) {
				(Some(start), _) => Some(Filled {
					start,
					fate: Default::default(),
				}),
				(None, Some(live)) => Some(Filled {
					start: Location {
						group: live.key,
						object: live.slice.skip,
					},
					fate: live.fate.clone(),
				}),
				(None, None) => None,
			};
			self.tail = start.map(tail);
			// The tail has its own cursor: fetched groups are not live arrival entries.
			range.start = Some(Location {
				group: next.group.saturating_add(1),
				object: 0,
			});
		} else if update.filter.is_some()
			&& let Some(filled) = &mut self.filled
			&& filled.fate.get() != Some(&Fate::Finished)
			&& range.excludes(
				filled.start.group,
				GroupSlice {
					skip: filled.start.object,
					until: self.range.slice(filled.start.group).until,
				},
			) {
			// The narrowing retires that stream, so another serves what is still selected of
			// its group. It starts over rather than where the old one got to: the reset drops
			// whatever was in flight.
			let start = range.start.map_or(filled.start, |start| start.max(filled.start));
			self.tail = None;
			if start.group == filled.start.group && range.reaches(start) {
				*filled = Filled {
					start,
					fate: Default::default(),
				};
				self.tail = Some(tail(start));
			}
		}
		let mut start = range.start.map_or(0, |start| start.group);
		if keep_floor {
			start = start.max(self.floor);
		}
		self.floor = start;
		let end = range.end.map_or(Bound::Unbounded, |end| Bound::Included(end.group));
		self.track.set_range((Bound::Included(start), end));
		self.range = range;
		if let ServePhase::Draining(_) = self.phase {
			self.phase = ServePhase::Serving;
		}
		Ok(fill.map(|fill| SubscriptionFill {
			fill,
			largest: edge.largest,
			request_id: update.request_id,
			track: cache,
			ranking: self.ranking.clone(),
			opened: self.opened.clone(),
		}))
	}

	/// Keep a live join where the track placed it; see [`LiveJoin`].
	fn keep_joined(&mut self) -> Result<(), Error> {
		if self.join != Some(LiveJoin::Latest) {
			return Ok(());
		}
		let Some(resolved) = self.track.resolved_keys([0]).pop().flatten() else {
			return Ok(());
		};
		// The latest group may be one its upstream only reported, still on its way.
		let reported = self.track.peek_largest().map_or(0, |largest| largest.group);
		let join = LiveJoin::At(resolved.start.max(self.floor.min(reported)));
		self.join = Some(join);
		let mut subscription = self.track.subscription();
		join.apply(&mut subscription);
		self.track.update(subscription)
	}

	/// Move the subscriber priority, for the group streams already open as well as later ones.
	fn set_priority(&mut self, priority: i8) -> Result<(), Error> {
		let subscription = self.track.subscription().prioritized(priority);
		self.track.update(subscription)?;
		// Only a closed channel refuses the write, and this is the producer, which never closes it.
		if let Ok(mut current) = self.priority.write() {
			*current = priority;
		}
		if let Some(datagrams) = &mut self.datagrams
			&& datagrams.demand
		{
			datagrams.consumer.set_priority(priority);
		}
		// One move for the whole subscription; its streams keep their place within it.
		if let Some(group) = &mut self.ranking.group {
			group.set_priority(crate::priority::group(priority, self.ranking.publisher));
		}
		Ok(())
	}

	/// The subscriber's NEW_GROUP_REQUEST counts as a join, judged by the track's refresh
	/// ratio rather than forwarded as is: every hop's cache holds the same group. One
	/// naming a group already held asks nothing, since that group is on its way.
	fn request_new_group(&self, value: u64) {
		if value != 0 && self.track.latest_key().is_some_and(|latest| value <= latest) {
			return;
		}
		self.track.ask(crate::model::track::Ask::Refresh);
	}

	/// Group streams opened so far.
	fn opened(&self) -> u64 {
		self.opened.load(Ordering::Relaxed)
	}

	/// Close every group stream still in flight. Dropping a group machine resets its
	/// stream, as a cancelled subscription's would; a drained track has none left.
	fn close_groups(&mut self) {
		self.tail = None;
		self.opening = None;
		self.children = kio::Tasks::new();
		self.datagrams = None;
	}

	/// Group machines held: the one waiting for stream credit, and those with a stream.
	#[cfg(test)]
	fn machines(&self) -> usize {
		self.children.len() + usize::from(self.opening.is_some())
	}

	/// Translate a model `track::Position` (frame ordinal) to a wire `END_OF_TRACK` location.
	fn wire_end(&self, end: track::Position) -> Option<track::Position> {
		if !self.timed || end.frame == 0 {
			return Some(end);
		}
		// Resolved while the end group was still cached.
		if let Some(resolved) = self.terminal.end.get().filter(|resolved| resolved.group == end.group) {
			return Some(*resolved);
		}
		let group = self.track.peek_group(end.group)?;
		match timed_end(&group, end.frame) {
			Some(frame) => Some(track::Position {
				group: end.group,
				frame,
			}),
			// An empty finished group was delivered, moving the subscriber's live edge past it.
			None if group.is_finished() && group.last_frame().is_none() => Some(track::Position {
				group: end.group.saturating_add(1),
				frame: 0,
			}),
			// An Object ID this copy cannot prove is no end to declare.
			None => None,
		}
	}

	/// Where the track ends, when the subscription ran to that end rather than stopping at
	/// its own range first.
	fn end(&self) -> Option<track::Position> {
		if self.datagram_track.is_some() {
			return None;
		}
		let ServePhase::Draining(Ok(Some(end))) = self.phase else {
			return None;
		};
		if self.terminal.sent.load(Ordering::Relaxed) {
			return None;
		}
		let wire = self.wire_end(end)?;
		let reached = self.range.end.is_none_or(|last| {
			if wire.frame == 0 {
				if last.group >= wire.group {
					true
				} else if last.group.saturating_add(1) == wire.group {
					// Ordinary finish() places the end at (G+1, 0): if the subscription capped
					// objects within group G, it reached the end only when its cap covers G's
					// last delivered object.
					last.object.is_none_or(|obj| match self.track.peek_group(last.group) {
						Some(group) => group_last_id(&group).is_none_or(|last_id| obj >= last_id),
						None => self.track.latest_key().is_none_or(|latest| latest < last.group),
					})
				} else {
					false
				}
			} else if last.group > wire.group {
				true
			} else if last.group < wire.group {
				false
			} else {
				last.object.is_none_or(|obj| obj.saturating_add(1) >= wire.frame)
			}
		});
		reached.then_some(wire)
	}

	/// Await [`EndOfTrack`].
	#[cfg(test)]
	async fn write_end_of_track(&mut self, end: track::Position) -> Result<(), Error> {
		let mut marker = EndOfTrack::new(end);
		kio::wait(|waiter| marker.poll(waiter, self)).await
	}

	fn serve_group(&mut self, group: group::Consumer, slice: GroupSlice) -> GroupServe {
		let group = if self.compression { group.compressed() } else { group };
		let key = group.start;
		let msg = ietf::GroupHeader {
			track_alias: self.request_id.0,
			group_id: key,
			sub_group_id: 0,
			// The publisher's own ranking of its tracks, which is what a relay
			// prefers when it can't pick between its subscribers' priorities. The
			// model ranks higher-first and this wire field lower-first.
			publisher_priority: super::priority::to_wire(self.track.info().priority),
			// A compressed object declares its inflated size among its properties. The
			// relay state and the Prior Group ID Gap add to these once the group settles
			// (see `GroupState::Describe`).
			flags: ietf::GroupFlags {
				has_extensions: self.compression,
				..Default::default()
			},
		};

		let rank = self.ranking.rank(Location {
			group: key,
			object: slice.skip,
		});
		let fate = Arc::new(OnceLock::new());
		if self.live.as_ref().is_none_or(|live| key >= live.key) {
			self.live = Some(LiveGroup {
				key,
				slice,
				fate: fate.clone(),
			});
		}
		let gap = self.track.skipped_below(key);
		GroupServe::new(self.session.clone(), msg, rank, group, self.version, slice)
			.gapped(gap)
			.counted(self.opened.clone())
			.terminal(self.terminal.clone())
			.bounded(self.bounds.consume(), fate)
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.datagram_track.is_some() {
			self.poll_datagrams(waiter);
		}
		let result = self.poll_groups(waiter);
		if self.datagram_track.is_none() {
			self.poll_datagrams(waiter);
		}
		result
	}

	fn poll_groups(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Before the groups, so one finishing on this poll sees an end declared beside it.
		if self.terminal.end.get().is_none()
			&& let Poll::Ready(Ok(end)) = self.track.poll_finished(waiter)
		{
			// A timed group's GROUP_FIN can still move the terminal ID until the group settles.
			if let Some(end) = self.wire_end(end) {
				let _ = self.terminal.end.set(end);
			}
		}
		match &self.phase {
			ServePhase::Serving => {}
			ServePhase::Draining(end) => {
				ready!(self.children.poll(waiter));
				return Poll::Ready(end.clone().map(|_| ()));
			}
			ServePhase::Failed(err) => return Poll::Ready(Err(err.clone())),
		}

		let _ = self.children.poll(waiter);
		loop {
			// Still serves the groups already started below.
			if self.budget.poll_yield(waiter).is_pending() {
				break;
			}
			if self.opening.is_none()
				&& let Some(tail) = self.tail.as_mut()
			{
				match kio::Task::poll(&mut tail.fetch, waiter) {
					Poll::Ready(result) => {
						let tail = self.tail.take().expect("polled above");
						if let Ok(group) = result {
							let until = self
								.range
								.end
								.filter(|end| end.group == tail.start.group)
								.and_then(|end| end.object)
								.map(|end| end.saturating_add(1));
							let opening = self.serve_group(
								group,
								GroupSlice {
									skip: tail.start.object,
									until,
								},
							);
							if let Some(filled) = &mut self.filled {
								filled.fate = opening.fate.clone();
							}
							self.opening = Some(opening);
						}
					}
					Poll::Pending => {}
				}
			}
			if let Some(opening) = &mut self.opening {
				let Poll::Ready(res) = opening.poll_open(waiter) else {
					break;
				};
				let opening = self.opening.take().expect("polled above");
				// A group that failed without a stream has nothing to reset.
				if res.is_ok() {
					self.children.push(opening);
				}
			}
			self.keep_joined()?;
			match self.track.poll_recv_group(waiter) {
				Poll::Ready(Ok(Some(group))) => {
					let key = group.start;
					tracing::debug!(subscribe = %self.request_id, track = %self.track.name(), key, "serving group");

					let mut slice = self.range.slice(key);
					if let Some(joined) = self.joined.filter(|joined| joined.group == key) {
						match joined.object.checked_add(1) {
							Some(next) => slice.skip = slice.skip.max(next),
							// The FETCH carries every object the group can hold.
							None => continue,
						}
					}
					if slice.until.is_some_and(|until| until <= slice.skip) {
						continue;
					}

					self.opening = Some(self.serve_group(group, slice));
				}
				Poll::Ready(Ok(None)) => {
					if self.tail.is_some() {
						return Poll::Pending;
					}
					// Exhausting an updated filter does not end the track. Keep the
					// request updatable once its current range runs out.
					if self.range.end.is_some() && self.track.poll_finished(waiter).is_pending() {
						let _ = self.children.poll(waiter);
						return Poll::Pending;
					}
					let end = match self.track.poll_finished(waiter) {
						Poll::Ready(Ok(end)) => Some(end),
						_ => None,
					};
					self.phase = ServePhase::Draining(Ok(end));
					return self.children.poll(waiter).map(Ok);
				}
				Poll::Ready(Err(err)) if self.track.lost_history(&err) => {
					if self.tail.is_some() {
						return Poll::Pending;
					}
					self.phase = ServePhase::Draining(Err(err.clone()));
					ready!(self.children.poll(waiter));
					return Poll::Ready(Err(err));
				}
				Poll::Ready(Err(err)) => {
					self.phase = ServePhase::Failed(err.clone());
					return Poll::Ready(Err(err));
				}
				Poll::Pending => break,
			}
		}
		// Newly created group machines start now rather than on the next wake.
		let _ = self.children.poll(waiter);
		Poll::Pending
	}
	/// Send every buffered datagram as an OBJECT_DATAGRAM with object ID 0.
	///
	/// Best-effort: an oversized or unencodable datagram is dropped. The datagram track
	/// ending or failing stops this and leaves the stream track alone.
	fn poll_datagrams(&mut self, waiter: &kio::Waiter) {
		loop {
			if self.budget.poll_yield(waiter).is_pending() {
				return;
			}
			let Some(forward) = self.datagrams.as_mut() else {
				return;
			};
			let publisher = match forward.publisher {
				Some(publisher) => publisher,
				None => match forward.consumer.poll_info(waiter) {
					Poll::Pending => return,
					Poll::Ready(Ok(info)) => *forward.publisher.insert(info.priority),
					Poll::Ready(Err(err)) => {
						tracing::debug!(%err, "datagram track ended before it started");
						self.datagrams = None;
						return;
					}
				},
			};
			let (datagram, wire) = match forward.consumer.poll_recv_wire(waiter) {
				Poll::Pending => return,
				Poll::Ready(Ok(Some(next))) => next,
				Poll::Ready(Ok(None)) => {
					self.datagrams = None;
					if let Some(track) = &self.datagram_track {
						let _ = track.finish_shared();
					}
					return;
				}
				Poll::Ready(Err(err)) => {
					tracing::debug!(%err, "stopping datagrams on this subscription");
					self.datagrams = None;
					if let Some(track) = &self.datagram_track {
						let _ = track.clone().abort(err);
					}
					return;
				}
			};
			// A datagram that crossed a legacy hop keeps its key; any other is keyed by its
			// timestamp, as a group is by its start.
			let key = wire.unwrap_or(datagram.timestamp.value());
			let sent = emit_datagram(
				&self.session,
				self.version,
				self.request_id.0,
				SendOptions {
					group: self.ranking.group.as_ref(),
					priority: crate::priority::in_group(key, 0, self.ranking.order),
				},
				publisher,
				key,
				&datagram,
			);
			if sent {
				forward.stats.meter().datagram(datagram.payload.len() as u64);
			}
		}
	}
}

/// Send one datagram track payload as OBJECT_DATAGRAM, object ID 0, best-effort. Returns
/// whether the transport took it.
fn emit_datagram(
	session: &Transport,
	version: Version,
	alias: u64,
	options: SendOptions<'_, GroupOf<Transport>>,
	publisher: i8,
	key: u64,
	datagram: &crate::datagram::Datagram,
) -> bool {
	let body = ietf::ObjectDatagram {
		track_alias: alias,
		group_id: key,
		object_id: None,
		publisher_priority: Some(super::priority::to_wire(publisher)),
		end_of_group: true,
		properties: None,
		body: ietf::DatagramBody::Payload(datagram.payload.clone()),
	};
	let Ok(body) = body.encode_bytes(version) else {
		tracing::debug!(key, "dropping a datagram this draft cannot encode");
		return false;
	};
	let max = session.max_datagram_size();
	if body.len() > max {
		tracing::debug!(
			key,
			size = body.len(),
			max,
			"dropping datagram larger than the transport limit"
		);
		return false;
	}
	session.send_datagram(body, options).is_ok()
}

/// Where one request's streams are ranked: the session's queue, keyed by the request's id
/// and following its subscriber priority.
#[derive(Clone)]
struct Ranking<G> {
	queue: PriorityQueue,
	/// The request's send group, which replaces the queue on a transport that has them.
	group: Option<G>,
	request_id: RequestId,
	priority: kio::Consumer<i8>,
	/// The publisher's priority for the track, breaking ties between requests at one
	/// subscriber priority.
	publisher: i8,
	/// The request's GROUP_ORDER, fixed for its life: no update carries it.
	order: Order,
}

impl<G: Clone> Ranking<G> {
	/// A stream carrying a group from `start` on, ranked among the request's others.
	fn rank(&self, start: Location) -> Rank<G> {
		if let Some(group) = &self.group {
			return Rank::Group {
				group: group.clone(),
				order: crate::priority::in_group(start.group, start.object, self.order),
			};
		}
		let applied = *self.priority.read();
		Rank::Queue(Queued {
			handle: self.queue.insert(
				Priority::new(applied, self.request_id.0, start.group)
					.with_publisher(self.publisher)
					.with_order(self.order)
					.with_start(start.object),
			),
			priority: self.priority.clone(),
			applied,
			order: self.order,
		})
	}
}

/// A send stream that follows its [`Rank`] until it settles, for one written by async code
/// rather than a [`GroupServe`] machine, which follows its own.
///
/// Every write and close poll applies a move first. A stream parked on its group still
/// polls its close to notice the subscriber leaving, so a move reaches the transport
/// whatever the stream waits on.
struct Ranked<T: crate::transport::poll::SendStream> {
	// Locked only by `poll_closed`, which observes through `&self` yet must still apply a
	// move; every other method reaches it through `get_mut`, which is free.
	inner: std::sync::Mutex<RankedInner<T>>,
}

struct RankedInner<T: crate::transport::poll::SendStream> {
	stream: T,
	/// Absent for a stream that only carries a refusal.
	rank: Option<Rank<T::Group>>,
}

impl<T: crate::transport::poll::SendStream> Ranked<T> {
	/// Wrap a stream opened with its rank's [options](Rank::options).
	fn new(stream: T, rank: Option<Rank<T::Group>>) -> Self {
		Self {
			inner: std::sync::Mutex::new(RankedInner { stream, rank }),
		}
	}

	fn get_mut(&mut self) -> &mut RankedInner<T> {
		self.inner.get_mut().unwrap()
	}
}

impl<T: crate::transport::poll::SendStream> RankedInner<T> {
	fn follow(&mut self, waiter: &kio::Waiter) {
		if let Some(rank) = &mut self.rank
			&& let Some(order) = rank.poll_moved(waiter)
		{
			self.stream.set_priority(order);
		}
	}
}

impl<T: crate::transport::poll::SendStream> crate::transport::poll::SendStream for Ranked<T> {
	type Error = T::Error;
	type Group = T::Group;
	type Offset = T::Offset;

	fn offset(&self) -> Self::Offset {
		self.inner.lock().unwrap().stream.offset()
	}

	fn poll_acked(&self, waiter: &kio::Waiter, offset: &Self::Offset) -> Poll<Result<(), Self::Error>> {
		self.inner.lock().unwrap().stream.poll_acked(waiter, offset)
	}

	fn observe_acks(&self, offset: &Self::Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.inner.lock().unwrap().stream.observe_acks(offset, report)
	}

	fn unsent(&self, offset: &Self::Offset) -> u64 {
		self.inner.lock().unwrap().stream.unsent(offset)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		let inner = self.get_mut();
		inner.follow(waiter);
		inner.stream.poll_write(waiter, buf)
	}

	fn poll_write_buf<B: bytes::Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		let inner = self.get_mut();
		inner.follow(waiter);
		inner.stream.poll_write_buf(waiter, buf)
	}

	fn poll_write_buf_fin<B: bytes::Buf>(
		&mut self,
		waiter: &kio::Waiter,
		buf: &mut B,
	) -> Poll<Result<usize, Self::Error>> {
		let inner = self.get_mut();
		inner.follow(waiter);
		inner.stream.poll_write_buf_fin(waiter, buf)
	}

	fn set_priority(&mut self, order: i64) {
		self.get_mut().stream.set_priority(order);
	}

	fn set_group(&mut self, group: &Self::Group) {
		self.get_mut().stream.set_group(group);
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		self.get_mut().stream.finish()
	}

	fn reset(&mut self, code: u32) {
		self.get_mut().stream.reset(code);
	}

	fn reset_at(&mut self, offset: &Self::Offset, code: u32) {
		self.get_mut().stream.reset_at(offset, code);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		let mut inner = self.inner.lock().unwrap();
		inner.follow(waiter);
		inner.stream.poll_closed(waiter)
	}
}

/// Write one group's frames in the negotiated draft's FETCH object layout.
///
/// The first object carries its absolute Group and Object IDs plus the priority;
/// every later one inherits them and increments the Object ID, so only a relayed
/// object's properties and the payload go on the wire. A fetch object has no status
/// field.
struct FetchGroupWrite {
	previous_group: Option<u64>,
	group: group::Consumer,
	key: u64,
	slice: GroupSlice,
	version: Version,
	priority: u8,
	/// The Object ID of the frame being read or written.
	index: u64,
	/// The Object ID written last.
	prior: Option<u64>,
	buf: arrayvec::ArrayVec<frame::Object, 8>,
	/// A long cached group is written a slice per poll, so the session's other tasks still run.
	budget: kio::coop::Budget,
	state: FetchGroupState,
	/// Bills the group's payload once the first poll has the stream to bill it on.
	meter: Option<crate::stats::Meter>,
	/// What follows the last object once every object is written: see [`Self::ending`].
	tail: Option<ietf::FetchObject>,
	/// Every object is written, and only the tail is left to flush.
	written: bool,
	/// Whether this fetch emits moq-timestamp Object IDs and TIMESTAMP_TIE properties.
	timed: bool,
	/// Whether a relayed group's wire Object IDs are served verbatim.
	relayed: bool,
	/// The moq-timestamp IDs this fetch assigns as it reads, when it derives them.
	ids: TimedIds,
}

enum FetchGroupState {
	/// Yield to the budget before reading on.
	Yield,
	/// Read whole cached objects, or else the next frame as it arrives.
	Read,
	/// Write the batch in `buf` from `next`, one object's payload at a time.
	Batch {
		next: usize,
		payload: Option<FetchPayloadWrite>,
	},
	/// Drain a frame before the slice, which still advances the cursor.
	Skip(frame::Consumer),
	/// Stream a frame whose header and size are buffered, chunk by chunk.
	Partial {
		frame: frame::Consumer,
		chunk: Option<bytes::Bytes>,
	},
}

impl FetchGroupWrite {
	fn new(
		mut group: group::Consumer,
		key: u64,
		slice: GroupSlice,
		version: Version,
		priority: u8,
	) -> Result<Self, Error> {
		// A relayed copy missing an Object ID it can't account for can't answer what upstream
		// would.
		if misses_head(&group, slice.skip) || group.wire().is_some_and(|wire| !wire.fetchable()) {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let relayed = group.wire().is_some();
		let timed = group.timescale().is_some();
		// A copy from another protocol derives moq-timestamp IDs, refusing a group that starts
		// past a frame whose ID it cannot prove.
		let (ids, index) = match timed && !relayed {
			true => {
				let ids = TimedIds::at(&group)?;
				(ids, ids.next_min())
			}
			// A FETCH's group may be found from its first object in range.
			false => (TimedIds::new(key), group.index()),
		};
		Ok(Self {
			previous_group: None,
			meter: Some(group.delegate()),
			index,
			group,
			key,
			slice,
			version,
			priority,
			prior: None,
			buf: arrayvec::ArrayVec::new(),
			budget: kio::coop::Budget::new(32),
			state: FetchGroupState::Yield,
			tail: None,
			written: false,
			timed,
			relayed,
			ids,
		})
	}

	/// Follow the last object with `tail`: draft-23 (section 3.2.2) makes a publisher mark
	/// an object known to end its Group, or the Track. Nothing is written after no object.
	fn ending(mut self, tail: Option<ietf::FetchObject>) -> Self {
		self.tail = tail;
		self
	}

	/// The cap is the Largest Object snapshot: the group may keep growing, but everything
	/// past the snapshot belongs to the subscription, not the fill.
	fn capped(slice: GroupSlice, index: u64) -> bool {
		slice.until.is_some_and(|until| index >= until)
	}

	/// The result once writing stops: a slice that ends before its cap lost objects. A cap
	/// past the group's terminal object ends at it, since that status is no frame.
	fn finish(&self) -> Result<(), Error> {
		let end_id = match self.group.end_object().filter(|_| self.relayed) {
			Some(end) => Some(end.id),
			None if self.group.end_object().is_some() => {
				Some(group_last_id(&self.group).map_or(0, |last| last.saturating_add(1)))
			}
			None => None,
		};
		let cap = self.slice.until.filter(|until| end_id.is_none_or(|end| *until <= end));
		match cap.is_some_and(|until| self.index < until) {
			true => Err(Error::Stream(StreamError::NotFound)),
			false => Ok(()),
		}
	}

	fn next_id(
		&mut self,
		fields: Option<&crate::model::object::Fields>,
		timestamp: crate::Timestamp,
	) -> Result<(u64, Option<Option<u64>>), Error> {
		Ok(if self.relayed {
			// A plain relayed object elides `fields` when its wire Object ID equals its ordinal.
			(fields.map_or(self.index, |fields| fields.id), None)
		} else if self.timed {
			let (id, tie) = self.ids.next(timestamp);
			(id, Some(tie))
		} else {
			(self.index, Some(None))
		})
	}

	/// The Group ID a group's first object carries: absolute on the stream's first object,
	/// else the delta past the prior group written, less one (ascending order).
	fn wire_group(&self) -> u64 {
		self.previous_group.map_or(self.key, |prior| self.key - prior - 1)
	}

	fn object<'a>(&self, frame: &'a frame::Object, tie: Option<Option<u64>>) -> Result<FetchObjectInfo<'a>, Error> {
		Ok(FetchObjectInfo {
			key: self.wire_group(),
			object: self.index,
			prior: fetch_prior(self.prior, self.index)?,
			priority: self.priority,
			inflated: frame.inflated,
			tie,
			version: self.version,
			fields: frame.fields.as_deref(),
			source: self.group.ietf(),
		})
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		if let Some(meter) = self.meter.take() {
			stream.bill(meter);
			stream.group();
		}
		let res = match self.written {
			true => Poll::Ready(Ok(())),
			false => self.poll_objects(waiter, stream),
		};
		let res = match res {
			Poll::Ready(Ok(())) => {
				self.written = true;
				// Parked on flow control with only the tail left, a group gone stale resets its
				// stream rather than pin its credit and rank.
				match self.poll_tail(waiter, stream) {
					Poll::Pending if self.poll_stale(waiter) => Poll::Ready(Err(Error::Stream(StreamError::Old))),
					tail => tail,
				}
			}
			other => other,
		};
		// Parked, perhaps right after writing a frame: an acknowledgement then wakes this to
		// bill it.
		if res.is_pending() {
			stream.poll_settle(waiter);
		}
		res
	}

	/// Write what follows the last object, if anything does, and flush it: the caller
	/// finishes the stream next, which wants nothing left buffered.
	fn poll_tail(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		if let Some(tail) = self.tail.take().filter(|_| self.prior.is_some()) {
			stream.buffer(&tail)?;
		}
		stream.poll_flush(waiter)
	}

	/// Whether the group expired, so a written stream awaiting its acknowledgement resets
	/// rather than hold the connection for stale bytes.
	fn poll_stale(&mut self, waiter: &kio::Waiter) -> bool {
		self.group.poll_expired(waiter)
	}

	fn poll_objects(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				FetchGroupState::Yield => {
					ready!(self.budget.poll_yield(waiter));
					if self.group.wire().is_some_and(|wire| !wire.fetchable())
						|| misses_head(&self.group, self.slice.skip)
					{
						return Poll::Ready(Err(Error::Stream(StreamError::NotSupported)));
					}
					if Self::capped(self.slice, self.index) {
						return Poll::Ready(self.finish());
					}
					self.state = FetchGroupState::Read;
				}
				FetchGroupState::Read => {
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					let step = match self.group.poll_read_objects(waiter, &mut self.buf) {
						Poll::Pending => match ready!(self.group.poll_next_frame(waiter))? {
							Some(frame) => FillStep::Partial(frame),
							None => FillStep::Done,
						},
						Poll::Ready(Ok(0)) => FillStep::Done,
						Poll::Ready(Ok(_)) => FillStep::Batch,
						Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					};
					match step {
						FillStep::Batch => self.state = FetchGroupState::Batch { next: 0, payload: None },
						FillStep::Partial(frame) => {
							let (id, tie) = self.next_id(frame.fields.as_deref(), frame.timestamp)?;
							self.index = id;
							if Self::capped(self.slice, self.index) {
								return Poll::Ready(self.finish());
							}
							if self.index < self.slice.skip {
								self.state = FetchGroupState::Skip(frame);
								continue;
							}
							let header = FetchObjectInfo {
								key: self.wire_group(),
								object: self.index,
								prior: fetch_prior(self.prior, self.index)?,
								priority: self.priority,
								inflated: frame.inflated,
								tie,
								version: self.version,
								fields: frame.fields.as_deref(),
								source: self.group.ietf(),
							};
							Publisher::buffer_fetch_object(stream, header)?;
							stream.buffer_varint(frame.size)?;
							stream.frame(frame.size, None);
							self.prior = Some(self.index);
							self.index += 1;
							self.state = FetchGroupState::Partial { frame, chunk: None };
						}
						FillStep::Done => {
							if let Some(fin) = group_fin(&self.group, &self.ids, self.version, None)? {
								self.index = fin.id;
								if self.index >= self.slice.skip && !Self::capped(self.slice, self.index) {
									Publisher::buffer_fetch_object(
										stream,
										FetchObjectInfo {
											key: self.wire_group(),
											object: fin.id,
											prior: fetch_prior(self.prior, fin.id)?,
											priority: self.priority,
											inflated: self.group.stored_compressed().then_some(0),
											tie: None,
											version: self.version,
											fields: Some(&fin),
											source: self.group.ietf().or(Some(self.version)),
										},
									)?;
									stream.buffer_varint(0)?;
									self.prior = Some(fin.id);
									self.index += 1;
								}
							}
							return Poll::Ready(self.finish());
						}
					}
				}
				FetchGroupState::Batch { next, payload } => {
					if let Some(write) = payload {
						let Poll::Ready(written) = write.poll(waiter, stream) else {
							return poll_parked(&mut self.group, waiter);
						};
						written?;
						*payload = None;
						self.index += 1;
						self.group.keep_alive();
						continue;
					}
					let Some(frame) = self.buf.get(*next) else {
						self.state = FetchGroupState::Yield;
						continue;
					};
					// Yield charged the first object before reading the batch.
					if *next > 0 {
						ready!(self.budget.poll_yield(waiter));
					}
					*next += 1;
					if Self::capped(self.slice, self.index) {
						return Poll::Ready(self.finish());
					}
					let frame = frame.clone();
					let (id, tie) = self.next_id(frame.fields.as_deref(), frame.frame.timestamp)?;
					self.index = id;
					if Self::capped(self.slice, self.index) {
						return Poll::Ready(self.finish());
					}
					if self.index < self.slice.skip {
						self.index += 1;
						self.group.keep_alive();
						continue;
					}
					let header = self.object(&frame, tie)?;
					Publisher::buffer_fetch_object(stream, header)?;
					self.prior = Some(self.index);
					let FetchGroupState::Batch { payload, .. } = &mut self.state else {
						unreachable!("writing a batch");
					};
					*payload = Some(FetchPayloadWrite::new(frame.frame.payload));
				}
				FetchGroupState::Skip(frame) => {
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					if ready!(frame.poll_read_chunk(waiter))?.is_none() {
						self.index += 1;
						self.state = FetchGroupState::Yield;
					}
				}
				FetchGroupState::Partial { frame, chunk } => {
					if chunk.is_none()
						&& !stream.is_flushed()
						&& let Poll::Ready(Some(bytes)) = frame.poll_read_chunk(waiter)?
					{
						*chunk = Some(bytes);
					}
					if chunk.is_none() {
						let Poll::Ready(flushed) = stream.poll_flush(waiter) else {
							return poll_parked(&mut self.group, waiter);
						};
						flushed?;
					}
					if let Some(bytes) = chunk {
						let Poll::Ready(written) = stream.poll_write_all(waiter, bytes) else {
							return poll_parked(&mut self.group, waiter);
						};
						written?;
						*chunk = None;
					}
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					match ready!(frame.poll_read_chunk(waiter))? {
						Some(bytes) => *chunk = Some(bytes),
						None => self.state = FetchGroupState::Yield,
					}
				}
			}
		}
	}
}

/// Write a whole fetch object's length and payload, after its header.
struct FetchPayloadWrite {
	payload: crate::frame::Payload,
	state: FetchPayloadState,
}

#[kio::machine(self.state: FetchPayloadState)]
impl FetchPayloadWrite {
	fn new(payload: crate::frame::Payload) -> Self {
		Self {
			payload,
			state: FetchPayloadState::Start,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		stream.buffer_varint(self.payload.len() as u64)?;
		stream.frame(self.payload.len() as u64, None);
		Poll::Ready(wait!(Payload => if self.payload.is_empty() {
			stream.poll_flush(waiter)
		} else {
			stream.poll_write_all(waiter, &mut self.payload)
		}))
	}
}

/// Send a track's original terminal on a separate stream when its group already sent FIN,
/// ranked as the group it ends.
struct EndOfTrack {
	end: track::Position,
	open: crate::transport::open::Open,
	state: EndOfTrackState,
}

#[kio::machine(self.state: EndOfTrackState)]
impl EndOfTrack {
	fn new(end: track::Position) -> Self {
		Self {
			end,
			open: Default::default(),
			state: EndOfTrackState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter, serve: &mut TrackServe) -> Poll<Result<(), Error>> {
		let mut rank: Rank<GroupOf<Transport>> = serve.ranking.rank(Location {
			group: self.end.group,
			object: self.end.frame,
		});
		let stream = wait!(Open => serve.session.poll_open_uni(&mut self.open, waiter, rank.options()))
			.map_err(|err| serve.version.transport_error(err))?;
		serve.opened.fetch_add(1, Ordering::Relaxed);
		let stream = Ranked::new(stream, Some(rank));
		let mut writer: Writer<Ranked<crate::transport::boxed::SendStream>, Version> =
			Writer::new(stream, serve.version);
		writer.buffer(&ietf::GroupHeader {
			track_alias: serve.request_id.0,
			group_id: self.end.group,
			sub_group_id: 0,
			publisher_priority: super::priority::to_wire(serve.track.info().priority),
			flags: ietf::GroupFlags {
				has_end: false,
				first_object: self.end.frame == 0,
				..Default::default()
			},
		})?;
		writer.buffer_varint(self.end.frame)?;
		writer.buffer_varint(0)?;
		writer.buffer_varint(END_OF_TRACK)?;
		wait!(Flush => writer.poll_flush(waiter))?;
		// Keeps the stream, and its rank, until the acknowledgement, like `settle`.
		writer.finish()?;
		Poll::Ready(wait!(Close => writer.poll_close(waiter)))
	}
}

/// A group stream's place in the session's send order: its subscription's priority, then
/// its key in the subscription's GROUP_ORDER.
enum Rank<G> {
	/// In the request's send group, at a place fixed for the stream's life: the request's
	/// priority moves the whole group.
	Group { group: G, order: i64 },
	/// In the session's queue, on a transport without send groups.
	Queue(Queued),
}

impl<G> Rank<G> {
	/// A group ranked only against itself, for driving one group machine alone.
	#[cfg(test)]
	fn solo(priority: kio::Consumer<i8>) -> Self {
		Self::Queue(Queued::solo(priority))
	}

	/// Where a newly opened stream goes.
	fn options(&mut self) -> SendOptions<'_, G> {
		match self {
			Self::Group { group, order } => SendOptions {
				group: Some(&*group),
				priority: *order,
			},
			Self::Queue(queued) => SendOptions {
				group: None,
				priority: queued.handle.send_order().into(),
			},
		}
	}

	/// A send order for the stream once the subscription priority or the queue moved it.
	fn poll_moved(&mut self, waiter: &kio::Waiter) -> Option<i64> {
		match self {
			Self::Group { .. } => None,
			Self::Queue(queued) => queued.poll_moved(waiter).map(Into::into),
		}
	}
}

/// A stream's entry in the session's queue, following its subscription's priority.
struct Queued {
	handle: PriorityHandle,
	/// The subscription's priority, followed while the stream is open.
	priority: kio::Consumer<i8>,
	/// The priority last applied to [`Self::handle`].
	applied: i8,
	/// The subscription's GROUP_ORDER, fixed for its life: no update carries it.
	order: Order,
}

impl Queued {
	/// A group ranked only against itself, for driving one group machine alone.
	#[cfg(test)]
	fn solo(priority: kio::Consumer<i8>) -> Self {
		let applied = *priority.read();
		Self {
			handle: PriorityQueue::default().insert(Priority::new(applied, 0, 0)),
			priority,
			applied,
			order: Order::Descending,
		}
	}

	/// A send order for the stream once the subscription priority or the queue moved it.
	fn poll_moved(&mut self, waiter: &kio::Waiter) -> Option<u8> {
		let applied = self.applied;
		let mut moved = None;
		if let Poll::Ready(Ok(priority)) = self.priority.poll(waiter, |priority| match **priority == applied {
			true => Poll::Pending,
			false => Poll::Ready(**priority),
		}) {
			self.applied = priority;
			moved = Some(PriorityHandle::send_order_of(self.handle.steer(priority, self.order)));
		}
		while let Poll::Ready(rank) = self.handle.poll_next(waiter) {
			moved = Some(PriorityHandle::send_order_of(rank));
		}
		moved
	}
}

/// Why to stop writing `group` while the transport parks it: the subscription's budget gave
/// it up, or the frames this cursor has yet to read are gone with no route to continue them.
/// A clean finish is no reason.
///
/// Waking on every frame written to a parked group costs what a reader parked at the live
/// edge already pays: each of its pending reads judges the budget too.
fn poll_given_up(group: &mut group::Consumer, waiter: &kio::Waiter) -> Option<Error> {
	if group.poll_expired(waiter) {
		return Some(Error::Stream(StreamError::Old));
	}
	match group.poll_finished(waiter) {
		Poll::Ready(Err(err)) => Some(err),
		_ => None,
	}
}

/// A fetch write parked on flow control: still pending, unless the group's budget gave it up,
/// as it does a subgroup stream's, since flow control must not pin a stale group.
fn poll_parked(group: &mut group::Consumer, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
	poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)))
}

/// Serves one group on its own unidirectional stream in the moq-transport
/// subgroup format.
struct GroupServe {
	session: Transport,
	/// The subscription's count of opened streams, bumped once this one opens.
	opened: Arc<AtomicU64>,
	/// Bills the group's payload as its stream delivers it.
	meter: crate::stats::Meter,
	msg: ietf::GroupHeader,
	rank: Rank<GroupOf<Transport>>,
	/// Its place in line for the peer's stream credit while it waits to open.
	open: crate::transport::open::Open,
	group: group::Consumer,
	/// The keys just below this group its track's publisher declared it never produced,
	/// which the group's first object names as its Prior Group ID Gap.
	group_gap: u64,
	version: Version,
	prior_object: Option<u64>,
	/// Lower bound on the next wire Object ID, for immediate `slice.until` completion.
	next_min_id: u64,
	/// Whether this stream emits moq-timestamp Object IDs and TIMESTAMP_TIE properties.
	timed: bool,
	/// Whether a relayed group's wire Object IDs are served verbatim.
	relayed: bool,
	/// The moq-timestamp IDs this stream assigns as it reads, when it derives them.
	ids: TimedIds,
	slice: GroupSlice,
	bounds: Option<kio::Consumer<ServeRange>>,
	fate: Arc<OnceLock<Fate>>,
	ended: bool,
	terminal: Option<Arc<Terminal>>,
	marked: bool,
	state: GroupState,
	/// A long cached group drains a slice per poll, so its siblings still run.
	budget: kio::coop::Budget,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk"
)]
enum GroupState {
	/// Waiting for stream credit on this machine's own session handle.
	Open,
	/// The stream is open, and its header waits for the group's relay state, which a relayed
	/// group settles after it becomes visible.
	Describe {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
	},
	/// Streaming objects: the write buffer drains first, then the pending chunk,
	/// then the pending frame, then the next frame.
	Serve {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		/// Pending frame and whether its header was written (false when draining a frame before `slice.skip`).
		frame: Option<(frame::Consumer, bool)>,
		chunk: Option<crate::frame::Payload>,
		batch: Box<arrayvec::ArrayVec<frame::Object, 8>>,
		batch_pos: usize,
	},
	/// Every frame is written and the FIN sent: wait for the acknowledgement so a
	/// late cancel or expiry can still reset the stream.
	Closed {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
	},
	Done,
}

impl kio::Task for GroupServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Errors just drop the writer, whose Drop resets the stream, exactly like
		// the old future being discarded.
		ready!(self.poll_serve(waiter)).map(|()| ()).unwrap_or(());
		Poll::Ready(())
	}
}

impl GroupServe {
	fn new(
		session: Transport,
		msg: ietf::GroupHeader,
		rank: Rank<GroupOf<Transport>>,
		mut group: group::Consumer,
		version: Version,
		slice: GroupSlice,
	) -> Self {
		Self {
			timed: group.timescale().is_some(),
			session,
			opened: Default::default(),
			meter: group.delegate(),
			ids: TimedIds::new(group.start),
			msg,
			rank,
			open: Default::default(),
			group,
			group_gap: 0,
			version,
			prior_object: None,
			next_min_id: 0,
			relayed: false,
			slice,
			bounds: None,
			fate: Default::default(),
			ended: false,
			terminal: None,
			marked: false,
			state: GroupState::Open,
			budget: kio::coop::Budget::new(32),
		}
	}

	fn bounded(mut self, bounds: kio::Consumer<ServeRange>, fate: Arc<OnceLock<Fate>>) -> Self {
		self.bounds = Some(bounds);
		self.fate = fate;
		self
	}

	/// Name `gap` keys below this group as never produced, on its first object.
	fn gapped(mut self, gap: u64) -> Self {
		self.group_gap = gap;
		self
	}

	/// A narrowed filter gives back a stream still writing objects it now excludes, whole
	/// group or within it, without ending its siblings. A stream whose FIN is already sent
	/// keeps the objects it delivered.
	fn poll_excluded(&self, waiter: &kio::Waiter) -> bool {
		if matches!(self.state, GroupState::Closed { .. }) {
			return false;
		}
		let excluded = self.bounds.as_ref().is_some_and(|bounds| {
			matches!(
				bounds.poll(waiter, |range| {
					if range.excludes(self.msg.group_id, self.slice) {
						Poll::Ready(())
					} else {
						Poll::Pending
					}
				}),
				Poll::Ready(Ok(()))
			)
		});
		if excluded {
			let _ = self.fate.set(Fate::Retired);
		}
		excluded
	}

	fn terminal(mut self, terminal: Arc<Terminal>) -> Self {
		self.terminal = Some(terminal);
		self
	}

	/// Count this group's stream into `opened` once it opens.
	fn counted(mut self, opened: Arc<AtomicU64>) -> Self {
		self.opened = opened;
		self
	}

	/// One past the last Object ID `group` holds, once a stream wrote every frame. A stream
	/// deriving moq-timestamp IDs passes its own `ids`, which stay exact once the copy shed the
	/// frames it read, where the copy's own edge could only estimate them.
	fn end_id(group: &group::Consumer, ids: Option<&TimedIds>) -> u64 {
		match ids {
			Some(ids) => ids.next_min(),
			None => group_last_id(group).map_or(0, |last| last.saturating_add(1)),
		}
	}

	/// The END_OF_GROUP status this stream ends with, once every frame is written: the one a
	/// moq-transport publisher sent, or for our own group, `id` (see [`Self::end_id`]) once it
	/// finished whole, unless the track's END_OF_TRACK marks the same place.
	fn end_object(
		group: &group::Consumer,
		terminal: Option<&Terminal>,
		key: u64,
		relayed: bool,
		id: u64,
	) -> Option<Arc<crate::model::object::Fields>> {
		if relayed && let Some(end) = group.end_object() {
			return Some(status_fields(end));
		}
		if relayed || (group.end().is_none() && group.end_object().is_none()) {
			return None;
		}
		let marked = terminal
			.and_then(|terminal| terminal.end.get())
			.is_some_and(|end| end.group == key && end.frame == id);
		(!marked).then(|| {
			Arc::new(crate::model::object::Fields {
				id,
				properties: Default::default(),
			})
		})
	}

	/// Fill in the header flags and the read slice from the group's relay state.
	fn describe(&mut self, wire: Option<group::Wire>) -> Result<(), Error> {
		let relayed = wire.is_some();
		// A moq-transport publisher's objects carry its own Prior Group ID Gap, which passes
		// through untouched, and only frame 0 names ours.
		if wire.is_some() || self.slice.skip > 0 {
			self.group_gap = 0;
		}
		self.relayed = relayed;
		let timed_egress = !relayed && self.timed;
		let flags = &mut self.msg.flags;
		flags.has_extensions |= wire.as_ref().is_some_and(|wire| wire.extensions) || self.group_gap > 0 || timed_egress;
		flags.first_object = match &wire {
			Some(wire) => wire.first_object && self.slice.skip <= wire.first_id,
			// A timed slice may still include the first object, even when that's GROUP_FIN.
			None if self.slice.skip == 0 => true,
			None if self.timed => self
				.group
				.timed_id(0)
				.or_else(|| {
					let edge = self.group.last_object_edge()?;
					(edge.next_frame == 0).then_some(edge.id)
				})
				.is_some_and(|id| id >= self.slice.skip),
			None => false,
		};
		// A stream capped by the range stops before the group may end, so its FIN cannot
		// claim END_OF_GROUP. Our own group may close without saying it is whole, which only
		// an explicit END_OF_GROUP once it finished does, so its FIN claims nothing either.
		flags.has_end = self.slice.until.is_none() && wire.as_ref().is_some_and(|wire| wire.has_end);
		if !relayed {
			if self.timed {
				// IDs are timestamp offsets: start at the first frame whose ID reaches the
				// slice, and continue the IDs from the frame before it. The ending is by ID too.
				if self.slice.skip > 0 {
					let frame = self
						.group
						.timed_frame(self.slice.skip)
						.ok_or(Error::Stream(StreamError::NotSupported))?;
					self.group.skip_to(frame);
				}
				self.ids = TimedIds::at(&self.group)?;
				self.next_min_id = self.ids.next_min();
			} else {
				// Only the end: a start would clamp past a prefix the group never held, which
				// `skip_to` leaves the read to fetch through the track's handlers or a front's
				// route, or to fail as `Lagged` when neither serves it.
				self.group.skip_to(self.slice.skip);
				self.group.end_at(self.slice.until);
			}
		}
		Ok(())
	}

	/// Wait for stream credit, leaving the machine to describe the group on its stream.
	/// Gives up once the group can no longer be sent, so a parked group never spends the
	/// credit it was waiting for on a reset.
	fn poll_open(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.poll_excluded(waiter) {
			self.state = GroupState::Done;
			return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
		}
		if !matches!(self.state, GroupState::Open) {
			return Poll::Ready(Ok(()));
		}
		if let Some(err) = poll_given_up(&mut self.group, waiter) {
			self.state = GroupState::Done;
			return Poll::Ready(Err(err));
		}
		// The current rank, so a move while parked applies to the stream as it opens.
		let _ = self.rank.poll_moved(waiter);
		let stream = match ready!(self.session.poll_open_group(
			&mut self.open,
			waiter,
			self.rank.options(),
			self.version.encode_stream_code(&StreamError::TooFarBehind),
		)) {
			Ok(stream) => stream,
			Err(err) => {
				self.state = GroupState::Done;
				return Poll::Ready(Err(self.version.transport_error(err)));
			}
		};
		self.opened.fetch_add(1, Ordering::Relaxed);

		let mut writer = Writer::new(stream, self.version);
		writer.bill(self.meter.clone());
		self.state = GroupState::Describe { writer };
		Poll::Ready(Ok(()))
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = self.poll_serving(waiter);
		// Parked, perhaps right after writing a frame: an acknowledgement then wakes this to
		// bill it, rather than the next frame or the stream's end.
		if res.is_pending()
			&& let GroupState::Serve { writer, .. } = &mut self.state
		{
			writer.poll_settle(waiter);
		}
		res
	}

	fn poll_serving(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.poll_excluded(waiter) {
			self.state = GroupState::Done;
			return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
		}
		// A REQUEST_UPDATE can move the subscriber priority while this stream is open, and
		// the session's other group streams can move its rank. Serve and Closed, the only
		// states holding a writer, apply the change; Open reads the current rank once it
		// gets its stream.
		let mut moved = self.rank.poll_moved(waiter);
		loop {
			match &mut self.state {
				GroupState::Open => {
					ready!(self.poll_open(waiter))?;
					// The current rank, which already includes anything `moved` saw.
					moved = None;
				}
				GroupState::Describe { writer } => {
					if let Some(priority) = moved.take() {
						writer.set_priority(priority);
					}
					// The peer closing first cancels the group.
					if writer.poll_closed(waiter).is_ready() {
						self.state = GroupState::Done;
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					let wire = match ready!(self.group.poll_wire(waiter)) {
						// Earlier ties can lift every subsequent Object ID. Recover before slicing,
						// then describe the replacement once its own relay state settles.
						Ok(None) if self.timed && self.group.first_frame() > 0 => {
							ready!(self.group.poll_head(waiter))?;
							continue;
						}
						Ok(wire) => wire,
						Err(err) => {
							self.state = GroupState::Done;
							return Poll::Ready(Err(err));
						}
					};
					let GroupState::Describe { mut writer } = std::mem::replace(&mut self.state, GroupState::Done)
					else {
						unreachable!("matched above");
					};
					self.describe(wire)?;
					writer.buffer(&self.msg)?;
					self.state = GroupState::Serve {
						writer,
						frame: None,
						chunk: None,
						batch: Box::new(arrayvec::ArrayVec::new()),
						batch_pos: 0,
					};
				}
				GroupState::Serve {
					writer,
					frame,
					chunk,
					batch,
					batch_pos,
				} => {
					if let Some(priority) = moved.take() {
						writer.set_priority(priority);
					}
					// The peer closing first cancels the group.
					if writer.poll_closed(waiter).is_ready() {
						self.state = GroupState::Done;
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					let res = 'serve: {
						loop {
							ready!(self.budget.poll_yield(waiter));
							// Take an available first chunk before flushing its header. When the
							// payload stalls, the header must still reach the peer.
							if chunk.is_none()
								&& let Some((pending, emit)) = frame
							{
								match pending.poll_read_chunk(waiter) {
									Poll::Ready(Ok(Some(next))) => {
										if !*emit {
											continue;
										}
										*chunk = Some(next.into());
									}
									Poll::Ready(Ok(None)) => *frame = None,
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => {}
								}
							}
							if chunk.is_none() {
								match writer.poll_flush(waiter) {
									Poll::Ready(Ok(())) => {}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Err(err);
										}
										return Poll::Pending;
									}
								}
							}
							if let Some(pending) = chunk {
								match writer.poll_write(waiter, pending) {
									Poll::Ready(Ok(_)) => {
										if !bytes::Buf::has_remaining(pending) {
											*chunk = None;
										}
									}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Err(err);
										}
										return Poll::Pending;
									}
								}
							} else if frame.is_some() {
								return Poll::Pending;
							} else if self.slice.until.is_some_and(|until| self.next_min_id >= until) {
								// Every subsequent Object ID is strictly >= next_min_id >= until,
								// so the slice cap is satisfied without waiting for another frame.
								break 'serve Ok(());
							} else if *batch_pos < batch.len() {
								let ordinal = self.group.index() - batch.len() as u64 + *batch_pos as u64;
								let batched = &mut batch[*batch_pos];
								let (id, tie) = if self.relayed {
									// A plain relayed object elides `fields` when its wire Object ID equals its ordinal.
									(batched.fields.as_ref().map_or(ordinal, |fields| fields.id), None)
								} else if self.timed {
									let (id, tie) = self.ids.next(batched.frame.timestamp);
									(id, Some(tie))
								} else {
									(ordinal, Some(None))
								};
								*batch_pos += 1;
								self.next_min_id = id.saturating_add(1);
								if self.slice.until.is_some_and(|until| id >= until) {
									break 'serve Ok(());
								}
								if id < self.slice.skip {
									continue;
								}
								let delta = object_delta(self.prior_object, id)?;
								buffer_object(
									writer,
									Object {
										delta,
										group_gap: (ordinal == 0 && self.group_gap > 0).then_some(self.group_gap),
										tie,
										timestamp: Some(batched.frame.timestamp),
										size: batched.payload.len() as u64,
										inflated: batched.inflated,
										status: 0,
										fields: batched.fields.as_deref(),
									},
									ObjectEncoding {
										extensions: self.msg.flags.has_extensions,
										version: self.version,
										source: self.group.ietf(),
									},
								)?;
								self.prior_object = Some(id);
								let payload = std::mem::take(&mut batched.frame.payload);
								if !payload.is_empty() {
									*chunk = Some(payload);
								}
								self.group.keep_alive();
							} else {
								match self.group.poll_read_objects(waiter, batch) {
									Poll::Ready(Ok(count)) if count > 0 => {
										*batch_pos = 0;
										continue;
									}
									// Finish through the common EOF path so a terminal status
									// follows batched frames just as it follows streamed frames.
									Poll::Ready(Ok(_)) => {}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => {}
								}

								match self.group.poll_next_frame(waiter) {
									Poll::Ready(Ok(Some(next))) => {
										let ordinal = self.group.index() - 1;
										let (id, tie) = if self.relayed {
											// A plain relayed object elides `fields` when its wire Object ID equals its ordinal.
											(next.fields.as_ref().map_or(ordinal, |fields| fields.id), None)
										} else if self.timed {
											let (id, tie) = self.ids.next(next.timestamp);
											(id, Some(tie))
										} else {
											(ordinal, Some(None))
										};
										self.next_min_id = id.saturating_add(1);
										if self.slice.until.is_some_and(|until| id >= until) {
											break 'serve Ok(());
										}
										if id < self.slice.skip {
											// The skipped partial frame still drains before the next object.
											*frame = Some((next, false));
											continue;
										}
										buffer_object(
											writer,
											Object {
												delta: object_delta(self.prior_object, id)?,
												group_gap: (ordinal == 0 && self.group_gap > 0)
													.then_some(self.group_gap),
												tie,
												timestamp: Some(next.timestamp),
												size: next.size,
												inflated: next.inflated,
												status: 0,
												fields: next.fields.as_deref(),
											},
											ObjectEncoding {
												extensions: self.msg.flags.has_extensions,
												version: self.version,
												source: self.group.ietf(),
											},
										)?;
										self.prior_object = Some(id);
										// An empty object has no payload to stream.
										if next.size > 0 {
											*frame = Some((next, true));
										}
									}
									Poll::Ready(Ok(None)) => {
										if self.marked || self.ended {
											break 'serve Ok(());
										}
										let gap =
											(self.group.index() == 0 && self.group_gap > 0).then_some(self.group_gap);
										let fin = group_fin(&self.group, &self.ids, self.version, gap)?;
										let end_oid = match &fin {
											Some(fin) => fin.id.checked_add(1).ok_or(Error::MalformedTrack)?,
											None => Self::end_id(
												&self.group,
												(self.timed && !self.relayed).then_some(&self.ids),
											),
										};
										if let Some(fin) = fin {
											if self.slice.until.is_some_and(|until| fin.id >= until) {
												break 'serve Ok(());
											}
											if fin.id >= self.slice.skip {
												buffer_object(
													writer,
													Object {
														delta: object_delta(self.prior_object, fin.id)?,
														group_gap: None,
														tie: None,
														size: 0,
														inflated: self.group.stored_compressed().then_some(0),
														status: 0,
														timestamp: None,
														fields: Some(&fin),
													},
													ObjectEncoding {
														extensions: true,
														version: self.version,
														source: self.group.ietf().or(Some(self.version)),
													},
												)?;
												self.prior_object = Some(fin.id);
												// Flush this last object even when no status follows.
												self.ended = true;
											}
										}
										if let Some(end) = Self::end_object(
											&self.group,
											self.terminal.as_deref(),
											self.msg.group_id,
											self.relayed,
											end_oid,
										) && end.id >= self.slice.skip && self
											.slice
											.until
											.is_none_or(|until| end.id < until)
										{
											buffer_object(
												writer,
												Object {
													delta: object_delta(self.prior_object, end.id)?,
													group_gap: None,
													tie: None,
													size: 0,
													inflated: None,
													status: 3,
													timestamp: None,
													fields: Some(&end),
												},
												ObjectEncoding {
													extensions: self.msg.flags.has_extensions,
													version: self.version,
													source: self.group.ietf(),
												},
											)?;
											self.ended = true;
											self.prior_object = Some(end.id);
											continue;
										}
										// The track ends right after this group's last object, so
										// the marker rides this stream rather than a separate one.
										// Not after an END_OF_GROUP already took that Object ID: a
										// track finished while it waited to flush ends on its own
										// stream instead.
										if let Some(end) =
											self.terminal.as_ref().and_then(|terminal| terminal.end.get())
											&& end.group == self.msg.group_id && end.frame == end_oid
											&& end_oid >= self.slice.skip && self
											.slice
											.until
											.is_none_or(|until| end_oid < until)
										{
											writer.buffer_varint(object_delta(self.prior_object, end.frame)?)?;
											if self.msg.flags.has_extensions {
												writer.buffer_varint(0)?;
											}
											writer.buffer_varint(0)?;
											writer.buffer_varint(END_OF_TRACK)?;
											self.marked = true;
											continue;
										}
										if self.ended {
											continue;
										}
										break 'serve Ok(());
									}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => return Poll::Pending,
								}
							}
						}
					};

					let GroupState::Serve { writer, .. } = std::mem::replace(&mut self.state, GroupState::Done) else {
						unreachable!()
					};
					match res {
						Ok(()) => {
							let mut writer = writer;
							match writer.finish() {
								Ok(()) => {
									let _ = self.fate.set(Fate::Finished);
									self.state = GroupState::Closed { writer };
								}
								Err(err) => return Poll::Ready(Err(err)),
							}
						}
						Err(err) => return Poll::Ready(Err(err)),
					}
				}
				GroupState::Closed { writer } => {
					if let Some(priority) = moved.take() {
						writer.set_priority(priority);
					}
					// Wait until everything is acknowledged by the peer so we can still
					// cancel the stream. poll_close releases the stream on completion so
					// the Drop fallback cannot reset the acknowledged stream.
					let res = match writer.poll_close(waiter) {
						Poll::Ready(res) => res,
						// Free stale bytes from the send window, including any END_OF_TRACK:
						// dropping the writer resets the stream. A bare FIN holds no bytes, and
						// resetting it can turn clean EOF into loss.
						Poll::Pending if self.group.poll_expired(waiter) && !writer.acknowledged() => {
							self.state = GroupState::Done;
							return Poll::Ready(Err(Error::Stream(StreamError::Old)));
						}
						Poll::Pending => return Poll::Pending,
					};
					let key = self.msg.group_id;
					self.state = GroupState::Done;
					// Only an acknowledged marker spares the standalone one: a stream reset
					// after its FIN may never deliver it.
					if res.is_ok()
						&& self.marked && let Some(terminal) = &self.terminal
					{
						terminal.sent.store(true, Ordering::Relaxed);
					}
					return Poll::Ready(res.map(|()| {
						tracing::debug!(key, "finished group");
					}));
				}
				GroupState::Done => return Poll::Ready(Ok(())),
			}
		}
	}
}

#[cfg(test)]
use super::object::END_OF_GROUP;
use super::object::END_OF_TRACK;

/// An object's header, with private relay fields when it came from an IETF peer.
struct Object<'a> {
	timestamp: Option<crate::Timestamp>,
	delta: u64,
	/// The Prior Group ID Gap our own object names, if any.
	group_gap: Option<u64>,
	/// `None` preserves relayed properties verbatim; `Some(tie)` rewrites/strips `TIMESTAMP_TIE`.
	tie: Option<Option<u64>>,
	size: u64,
	inflated: Option<u64>,
	status: u64,
	fields: Option<&'a crate::model::object::Fields>,
}

struct ObjectEncoding {
	extensions: bool,
	version: Version,
	/// The draft the track's publisher spoke, which serialized the objects' properties.
	source: Option<Version>,
}

fn object_delta(prior: Option<u64>, id: u64) -> Result<u64, Error> {
	match prior {
		None => Ok(id),
		Some(prior) => id
			.checked_sub(prior)
			.and_then(|step| step.checked_sub(1))
			.ok_or(Error::MalformedTrack),
	}
}

/// Withdraw one PUBLISH_NAMESPACE request by cancelling it in both directions, best effort:
/// the peer may already be gone. A FIN is only allowed to end SUBSCRIBE_NAMESPACE and
/// SUBSCRIBE_TRACKS.
fn end_request(mut stream: Stream<Transport, Version>) {
	stream.reader.abort(&Error::Stream(StreamError::Cancel));
	stream.writer.abort(&Error::Stream(StreamError::Cancel));
}

/// A status object's fields, without properties, which it may not carry.
fn status_fields(end: std::sync::Arc<crate::model::object::Fields>) -> std::sync::Arc<crate::model::object::Fields> {
	match end.properties.is_empty() {
		true => end,
		false => std::sync::Arc::new(crate::model::object::Fields {
			id: end.id,
			properties: Default::default(),
		}),
	}
}

fn buffer_object<W: crate::transport::poll::SendStream>(
	writer: &mut Writer<W, Version>,
	object: Object<'_>,
	encoding: ObjectEncoding,
) -> Result<(), Error> {
	writer.buffer_varint(object.delta)?;
	if encoding.extensions {
		let ext = match object.fields {
			Some(fields) => {
				super::object::write_with_tie(&fields.properties, encoding.source, encoding.version, object.tie)?
			}
			None => super::object::own_properties(object.group_gap, object.tie.flatten(), encoding.version)?,
		};
		let ext = super::object::compression(ext, encoding.version, object.inflated)?;
		writer.buffer_varint(ext.len() as u64)?;
		writer.buffer_raw(&ext);
	}
	writer.buffer_varint(object.size)?;
	if object.size == 0 {
		writer.buffer_varint(object.status)?;
	}
	// A status object carries no frame.
	if object.status == 0 {
		writer.frame(object.size, object.timestamp);
	}
	Ok(())
}

/// One advertisement: the PUBLISH_NAMESPACE request stream it rides on.
struct NamespaceRequest {
	path: crate::Path,
	stream: Stream<Transport, Version>,
	messages: super::request_stream::Messages,
	/// One early OK, held until our request message flushes before admitting more work.
	answer: Option<super::request_stream::Framed>,
	/// The auth named by the current or buffered advertisement, held so the credential
	/// stays presented while the peer may use it.
	auth: Option<crate::auth::Credential>,
	/// Whether the peer accepted the initial advertisement.
	accepted: bool,
	/// Waiting in [`Namespaces::updates`] for a request ID.
	queued: bool,
	/// The one message still writing or awaiting an answer.
	pending: Option<NamespacePending>,
	/// Marks this request woken when its stream can write or has an answer.
	waker: std::task::Waker,
	/// Keeps `waker` registered on the stream between passes.
	park: kio::Park,
}

/// A message's answer deadline begins only once its bytes reach the transport.
enum NamespacePending {
	/// Keep the previous credential presented until the update leaves the buffer.
	Writing {
		_auth: Option<crate::auth::Credential>,
	},
	Answer(crate::clock::Instant),
}

#[cfg(test)]
mod group_priority_test;

#[cfg(test)]
mod subscribe_cursor_test;

#[cfg(test)]
mod serve_tests;

#[cfg(test)]
mod tests;

/// The live edge a SUBSCRIBE resolves against, snapshotted once so the subscription
/// floor, the fill cap, and the advertised LARGEST_OBJECT all agree on where it is.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct LiveEdge {
	/// The newest group key, `None` before any group exists.
	latest: Option<u64>,
	/// The precise Largest Object: the newest object held, skipping a newest group whose
	/// frames cannot be read. `None`, advertising nothing, when no object is held or a newer
	/// group is only `reported`.
	largest: Option<Location>,
	/// Where a Next Object subscription begins: one past the Largest Object, or past a
	/// newest group that cannot be read. When the edge is imprecise this falls back to the
	/// next group boundary: never below the true Next Object, at worst under-delivering the
	/// current group's tail.
	next: Option<Location>,
	/// The group a moq-lite upstream reported past everything held, when it is `latest`.
	reported: Option<u64>,
}

impl LiveEdge {
	/// The current group, and the last location a fill can reach: the Largest Object, or the
	/// end of the group before a `reported` one, which the subscription takes whole. `None`
	/// when no fill is servable.
	fn fill_cap(self) -> Option<(u64, EndLocation)> {
		match (self.largest, self.reported) {
			(Some(largest), _) => Some((
				largest.group,
				EndLocation {
					group: largest.group,
					object: Some(largest.object),
				},
			)),
			(None, Some(group)) => Some((
				group,
				EndLocation {
					group: group.checked_sub(1)?,
					object: None,
				},
			)),
			(None, None) => None,
		}
	}
}

/// The live edge a subscription joins at: [`held_edge`], or the group a moq-lite upstream
/// reported past it, whose objects are still in flight to this copy.
///
/// That report counts frames, which name no egress Object ID, so nothing is advertised as
/// Largest Object rather than an older group's, and a Next Object join takes the reported
/// group whole instead of skipping its head.
fn live_edge(track: &track::Consumer) -> LiveEdge {
	let held = held_edge(track);
	match track.reported_frame() {
		Some(reported) if held.latest.is_none_or(|latest| reported.group > latest) => LiveEdge {
			latest: Some(reported.group),
			largest: None,
			next: Some(Location {
				group: reported.group,
				object: 0,
			}),
			reported: Some(reported.group),
		},
		_ => held,
	}
}

/// Snapshot the newest edge of a track known in egress Object IDs: moq-timestamp IDs on a
/// timed track, frame ordinals on an untimed one, or a relayed copy's own. A FETCH weighs a
/// newer moq-lite report against it separately.
fn held_edge(track: &track::Consumer) -> LiveEdge {
	let reported = track
		.reported_object()
		.map(|(group, object)| Location { group, object });
	let cached = cached_edge(track);
	match reported.filter(|reported| {
		cached
			.largest
			.is_none_or(|cached| (reported.group, reported.object) > (cached.group, cached.object))
	}) {
		Some(largest) => LiveEdge {
			latest: cached.latest.max(Some(largest.group)),
			largest: Some(largest),
			next: Some(Location {
				group: largest.group,
				object: largest.object.saturating_add(1),
			}),
			reported: None,
		},
		None => cached,
	}
}

/// Whether a FETCH from Object `skip` reaches below a timestamp-ID copy relayed from a stream
/// that started past the group's first object: timestamp IDs skip ticks with no gap mark, so
/// that copy can't prove what came before its first object.
fn misses_head(group: &group::Consumer, skip: u64) -> bool {
	group.timescale().is_some()
		&& group
			.wire()
			.is_some_and(|wire| !wire.first_object && skip < wire.first_id)
}

/// Only an actual end reached by reading the group can produce GROUP_FIN. A range cap
/// or a bare FIN carries none. Relays keep the publisher's Object ID and property block.
fn group_fin(
	group: &group::Consumer,
	ids: &TimedIds,
	version: Version,
	gap: Option<u64>,
) -> Result<Option<Arc<crate::model::object::Fields>>, Error> {
	let Some(end) = group
		.end()
		.filter(|_| group.timescale().is_some() && group.index() >= group.frame_count() as u64)
	else {
		return Ok(None);
	};
	if let Some(fin) = group.group_fin() {
		return Ok(Some(fin));
	}
	Ok(Some(Arc::new(super::object::group_fin(
		group.start,
		ids.prior,
		end,
		version,
		gap,
	)?)))
}

/// The Object ID of the group's last object on egress: the relayed one, a moq-timestamp ID
/// on a timed track, or the last ordinal.
fn group_last_id(group: &group::Consumer) -> Option<u64> {
	group.last_object_edge().map(|object| object.id)
}

/// The moq-timestamp Object ID a track ending before frame `frame` of `group` ends at: one
/// past the last frame before it. `None` when this copy cannot prove that ID, or the group
/// finished empty, so nothing in it precedes the end.
fn timed_end(group: &group::Consumer, frame: u64) -> Option<u64> {
	if frame == 0 {
		return Some(0);
	}
	let frames = group.settled_frames()? as u64;
	if frames == 0 {
		return None;
	}
	let frame = frame.min(frames);
	if frame == frames && group.end().is_some() {
		let edge = group.last_object_edge()?;
		return (!edge.estimated).then_some(edge.id)?.checked_add(1);
	}
	// A relayed copy serves its upstream's IDs verbatim, which need not be the ones its
	// timestamps derive, so only its last relayed data object places an end after it: an
	// END_OF_GROUP already relayed holds that ID, and is no object the end follows.
	if group.wire().is_some() {
		return match group.last_frame() {
			Some(last) if frame == last + 1 => group.last_data_object().map(|id| id.saturating_add(1)),
			_ => None,
		};
	}
	group.timed_id(frame - 1).map(|id| id.saturating_add(1))
}

/// Assigns moq-timestamp Object IDs to a group's frames as one stream reads them in order
/// (draft-lcurley-moq-timestamp): each is its timestamp's offset from the group start, or one
/// past the previous ID when a run of tied timestamps pushed that ID higher.
#[derive(Clone, Copy, Debug)]
struct TimedIds {
	start: u64,
	/// The previous frame's Object ID.
	prior: Option<u64>,
}

impl TimedIds {
	fn new(start: u64) -> Self {
		Self { start, prior: None }
	}

	/// The IDs of `group` read from where its cursor sits, which follow the ID of the frame
	/// before it, as [`Self::next`]:
	/// [`StreamError::NotSupported`] when this copy no longer holds the frames that decide it.
	fn at(group: &group::Consumer) -> Result<Self, Error> {
		let prior = match group.index() {
			// Even its first frame may not be the group's: `timed_frame` is `None` for any copy
			// that can't derive its IDs.
			0 => {
				group.timed_frame(0).ok_or(Error::Stream(StreamError::NotSupported))?;
				None
			}
			index => Some(
				group
					.timed_id(index - 1)
					.ok_or(Error::Stream(StreamError::NotSupported))?,
			),
		};
		Ok(Self {
			start: group.start,
			prior,
		})
	}

	/// The lowest ID the next frame can take.
	fn next_min(&self) -> u64 {
		self.prior.map_or(0, |prior| prior.saturating_add(1))
	}

	/// The next frame's ID and its `TIMESTAMP_TIE`, `None` when zero. Its `timestamp` is in
	/// the track's timescale.
	fn next(&mut self, timestamp: crate::Timestamp) -> (u64, Option<u64>) {
		let (id, tie) = super::object::timestamp_object_id(self.start, self.prior, timestamp.value());
		self.prior = Some(id);
		(id, (tie > 0).then_some(tie))
	}
}

/// The live objects immediately readable in this cache.
fn cached_edge(track: &track::Consumer) -> LiveEdge {
	let Some(latest) = track.latest_key() else {
		return LiveEdge::default();
	};

	match track.peek_latest() {
		Some(group) if group.start == latest => {
			let largest = match group_last_id(&group) {
				Some(object) => Some(Location { group: latest, object }),
				// A group with no frames yet has no objects, so the largest sits in an
				// earlier group. Walk back through the cache to find it, or a peer that
				// subscribes in the instant between a group's creation and its first
				// frame is told the track is empty and gets no fill.
				None => largest_before(track, latest),
			};
			// One past the edge, even when the edge sits below the newest group: a group
			// may keep writing after a newer one exists, and a floor above the true Next
			// Object would strand those objects between the fill cap and the
			// subscription. With no readable object anywhere, the newest group's start
			// excludes nothing the cache can still name.
			let next = match largest {
				Some(largest) => Location {
					group: largest.group,
					object: largest.object.saturating_add(1),
				},
				None => Location {
					group: latest,
					object: 0,
				},
			};
			LiveEdge {
				latest: Some(latest),
				largest,
				next: Some(next),
				reported: None,
			}
		}
		// The newest group cannot be read, such as one aborted when this copy went idle, so
		// the largest is the last object held before it, and nothing of the newest group
		// can be served, so a subscription starts past it.
		_ => LiveEdge {
			latest: Some(latest),
			largest: largest_before(track, latest),
			next: Some(Location {
				group: latest.saturating_add(1),
				object: 0,
			}),
			reported: None,
		},
	}
}

/// The last object below `key`: the nearest earlier cached group that has started a
/// frame, walked in cache order so legal gaps in the group numbering are crossed. Empty
/// groups exist for at most the instant between creation and first frame, so the walk is
/// one step in practice. A group evicted from the cache is not visible, which is fine:
/// Largest Object is the track from this publisher's perspective, and that is the cache.
fn largest_before(track: &track::Consumer, key: u64) -> Option<Location> {
	let mut key = key;
	loop {
		let group = track.peek_before(key)?;
		if let Some(object) = group_last_id(&group) {
			return Some(Location {
				group: group.start,
				object,
			});
		}
		key = group.start;
	}
}

/// The Locations a SUBSCRIBE's Location Filter selects, resolved against the live edge.
///
/// `start: None` joins at the beginning of the latest group, which is what moq-lite means
/// by joining a live track. An explicit start is honored down to the object: the start
/// group is served from `start.object` and the end group up to `end.object`, so a filter
/// is never widened into objects the subscriber excluded.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct ServeRange {
	/// The first Location to serve, or `None` for the start of the latest group.
	start: Option<Location>,
	/// Where the range ends, inclusive. `None` is open ended. The subscription stays
	/// open once the range is exhausted; draft-22 removed the notion of a filter ending
	/// a subscription.
	end: Option<EndLocation>,
}

impl ServeRange {
	/// Where a fill covering this range's prefix leaves the live tail.
	fn fill_tail(self, fill: Option<FillServe>, edge: LiveEdge) -> Option<Location> {
		let next = edge.next?;
		let (_, cap) = edge.fill_cap()?;
		let requested = self.start.unwrap_or(Location {
			group: edge.latest.unwrap_or(0),
			object: 0,
		});
		if (requested.group, requested.object) > (next.group, next.object) {
			return None;
		}
		let (start, end) = match fill? {
			FillServe::Range { start, last, until } => (
				start,
				EndLocation {
					group: last,
					object: until.and_then(|until| until.checked_sub(1)),
				},
			),
			_ => return None,
		};
		((requested.group, requested.object) >= (start.group, start.object)
			&& end.group == cap.group
			&& match cap.object {
				Some(largest) => end.object.is_none_or(|object| object >= largest),
				None => end.object.is_none(),
			})
		.then_some(next)
	}

	/// Whether this range ends at `location` or later.
	fn reaches(&self, location: Location) -> bool {
		self.end.is_none_or(|end| {
			end.group > location.group
				|| (end.group == location.group && end.object.is_none_or(|object| object >= location.object))
		})
	}

	/// Whether `other` selects nothing outside this range. A start not yet resolved to a
	/// Location compares as outside.
	fn contains(&self, other: ServeRange) -> bool {
		let start = match (self.start, other.start) {
			(Some(ours), Some(theirs)) => theirs >= ours,
			_ => false,
		};
		// An end without an object is the whole group.
		let last = |end: EndLocation| (end.group, end.object.is_none(), end.object);
		start
			&& self
				.end
				.is_none_or(|ours| other.end.is_some_and(|theirs| last(theirs) <= last(ours)))
	}

	/// Whether this range drops objects a stream serving `slice` of group `key` would send.
	fn excludes(&self, key: u64, slice: GroupSlice) -> bool {
		let ours = self.slice(key);
		self.start.is_some_and(|start| key < start.group)
			|| self.end.is_some_and(|end| key > end.group)
			|| ours.skip > slice.skip
			|| ours
				.until
				.is_some_and(|until| slice.until.is_none_or(|theirs| until < theirs))
	}

	/// The objects of group `key` this range selects; interior groups are served whole.
	fn slice(&self, key: u64) -> GroupSlice {
		GroupSlice {
			skip: match self.start {
				Some(start) if start.group == key => start.object,
				_ => 0,
			},
			until: match self.end {
				Some(end) if end.group == key => end.object.map(|object| object.saturating_add(1)),
				_ => None,
			},
		}
	}

	/// Ask for this range, resolved from `filter` against `edge`. A filter other than an
	/// absolute one starting at the latest group or past it stays a [`LiveJoin`], where `joined`
	/// already is, which the serve's floor trims to the range: a time start there would also have the route replay
	/// what it retains. On a track with no group yet it asks from the oldest group, since
	/// nothing is retained, and a live join would start at whichever group lands first. Only one
	/// that `knows_edge` is such a track: until its upstream says where the live edge is, a cold
	/// copy looks the same, and stays a live join for the upstream to place.
	/// Returns that join.
	fn request(
		&self,
		subscription: &mut Subscription,
		filter: Filter,
		edge: LiveEdge,
		knows_edge: bool,
		joined: Option<LiveJoin>,
	) -> Option<LiveJoin> {
		let live = !matches!(filter, Filter::Absolute { .. })
			&& self.end.is_none()
			&& match edge.latest {
				Some(latest) => self.start.is_none_or(|start| start.group >= latest),
				None => !knows_edge,
			};
		if live {
			let join = joined.unwrap_or(LiveJoin::Latest);
			join.apply(subscription);
			return Some(join);
		}
		// From time zero rather than with no start: replacing a live join's range with an
		// equal one would leave it where it already resolved.
		ServeRange {
			start: self.start.or(Some(Location { group: 0, object: 0 })),
			..*self
		}
		.apply(subscription);
		None
	}

	/// Bound `subscription` to the whole groups this range touches: a model subscription
	/// starts and ends on a group boundary, and [`GroupSlice`] cuts the objects when serving.
	fn apply(&self, subscription: &mut Subscription) {
		*subscription = std::mem::take(subscription).with_span(
			self.start.map(|start| start.group),
			self.end.and_then(|end| end.group.checked_add(1)),
		);
	}
}

/// How a SUBSCRIBE without an absolute start joins the live feed.
///
/// It asks for the latest group: a range reaching back would have a relay's route replay
/// everything it retains, and SUBSCRIBE_OK then name the oldest group replayed so far as
/// Largest. Once the track places it, it asks for every group from there on: this draft's
/// SUBSCRIBE carries no max age, so none expires short of the publisher's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveJoin {
	/// No group places it yet.
	Latest,
	/// It joined at this group.
	At(u64),
}

impl LiveJoin {
	/// Ask for this join alone, at the policy `subscription` has.
	fn apply(self, subscription: &mut Subscription) {
		let start = match self {
			Self::Latest => track::Start::LATEST,
			Self::At(group) => track::Start::Time(group),
		};
		let join = track::Range::from(start).with_policy(subscription.policy());
		*subscription = std::mem::take(subscription).with_ranges([join]);
	}
}

/// The slice of one group a subscription's [`ServeRange`] selects.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct GroupSlice {
	/// Frames dropped from the front; also the first written object's absolute id.
	skip: u64,
	/// One past the last object to write, when the filter ends inside this group.
	until: Option<u64>,
}

/// The Locations a single Location Filter selects, resolved against the live edge.
///
/// Fails with [`StreamError::NotSupported`] for a Relative filter counting back past the current
/// group: keys are group starts, so no arithmetic on one counts groups, and a moq-lite range
/// has no such start to serve it with.
fn filter_range(filter: Filter, edge: LiveEdge) -> Result<ServeRange, Error> {
	Ok(match filter {
		// No restriction. moq-lite starts at the beginning of the latest group, which is
		// the join point it is built around; a subscription passes objects as they are
		// published, so an absent filter is not a request to replay history. A subscriber
		// that wants the track from its start fetches the groups before the live one.
		Filter::Unfiltered => ServeRange::default(),
		// `{Largest.Group, Largest.Object + 1}`. Everything below it, including the
		// already-published head of the current group, is outside the requested range,
		// so the join is mid-group by construction. The draft pairs this with a fill
		// when the subscriber wants the head; see `run_fill`.
		Filter::NextObject => ServeRange {
			start: edge.next,
			end: None,
		},
		// `{Largest.Group + 1 - groups, 0}`, counted in groups: 0 is the next group and 1 is
		// the current one, a live join. Counted from `Largest.Group`, which sits below the
		// newest group while that group has no objects yet; only with no largest at all does
		// the newest group stand in for it.
		Filter::Relative(groups @ (0 | 1)) => ServeRange {
			start: edge
				.largest
				.map(|largest| largest.group)
				.or(edge.latest)
				.map(|group| Location {
					group: match groups {
						0 => group.saturating_add(1),
						_ => group,
					},
					object: 0,
				}),
			end: None,
		},
		Filter::Relative(_) => return Err(Error::Stream(StreamError::NotSupported)),
		Filter::Absolute { start, end } => ServeRange {
			start: Some(start),
			end,
		},
	})
}

/// What a draft-22 fill request resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillServe {
	/// The range is empty, so no fetch stream is opened at all.
	Empty,
	/// The groups from `start` through `last`, oldest first: delivery in `last` stops before
	/// `until` when set (the current group is capped at the Largest Object snapshot; a whole
	/// past group reads to its end).
	Range {
		start: Location,
		last: u64,
		until: Option<u64>,
	},
	/// Object filters that this publisher cannot serve.
	Unsupported,
}

/// Resolve a fill request using the Fetch rules: relative to Largest Object and never
/// extending beyond it, or beyond the group before one only reported. An omitted Location Filter inherits the subscription's.
fn fill_range(fill: ietf::Fill, subscription: Filter, edge: LiveEdge) -> FillServe {
	// A Range Filter narrows which objects pass, which we do not implement; serving the
	// unfiltered range instead would deliver objects the peer excluded, so refuse it.
	if fill.range_filters {
		return FillServe::Unsupported;
	}
	let filter = fill.filter.unwrap_or(subscription);

	// Nothing published (or no precise edge to cap at) means no fill is servable; an
	// empty range opens no stream.
	let Some((current, cap)) = edge.fill_cap() else {
		return FillServe::Empty;
	};

	let start = match filter {
		// A Fetch without a filter is the whole track up to Largest Object.
		Filter::Unfiltered => Location { group: 0, object: 0 },
		// One past the edge, which for a Fetch is always empty.
		Filter::NextObject => return FillServe::Empty,
		// Counting further back would be group arithmetic on keys that are starts.
		Filter::Relative(groups @ (0 | 1)) => Location {
			group: current.saturating_add(1).saturating_sub(groups),
			object: 0,
		},
		Filter::Relative(_) => return FillServe::Unsupported,
		Filter::Absolute { start, .. } => start,
	};

	// Cap the requested end there. An end with no object is the whole group.
	let end = match filter {
		Filter::Absolute { end: Some(end), .. }
			if end.group < cap.group
				|| (end.group == cap.group
					&& end
						.object
						.is_some_and(|object| cap.object.is_none_or(|largest| object < largest))) =>
		{
			end
		}
		_ => cap,
	};

	if start.group > end.group || (start.group == end.group && end.object.is_some_and(|object| object < start.object)) {
		return FillServe::Empty;
	}
	// Groups go out oldest first, as a range FETCH serves them.
	if start.group != end.group && fill.group_order == Some(ietf::GroupOrder::Descending) {
		return FillServe::Unsupported;
	}

	FillServe::Range {
		start,
		last: end.group,
		until: end.object.map(|object| object.saturating_add(1)),
	}
}

#[cfg(test)]
mod range_tests;

#[cfg(test)]
mod fill_range_tests;

#[cfg(test)]
mod compression_tests;
