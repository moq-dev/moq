use super::*;

#[cfg_attr(
	target_pointer_width = "64",
	expect(
		clippy::large_enum_variant,
		reason = "returned from one poll and matched at once, so its size never sits in a task"
	)
)]
pub(super) enum FillStep {
	Batch,
	Partial(frame::Consumer),
	Done,
}

/// Where a fetch object sits relative to the one written before it on the same stream.
#[derive(Clone, Copy)]
pub(super) enum FetchPrior {
	/// The first object on the stream.
	None,
	/// The next object of the same group.
	Same(Option<u64>),
}

/// The span a FETCH answers, as a standalone FETCH spells it.
#[derive(Clone, Copy)]
pub(super) struct FetchRange {
	/// The first Location.
	pub(in crate::ietf::publisher) start: Location,
	/// The exclusive end: End Object 0 includes the whole End Group.
	pub(in crate::ietf::publisher) end: Location,
}

impl FetchRange {
	/// The first Object ID read from group `key`.
	pub(in crate::ietf::publisher) fn skip(&self, key: u64) -> u64 {
		match key == self.start.group {
			true => self.start.object,
			false => 0,
		}
	}

	/// The exclusive Object ID bound in group `key`, or `None` to read it whole.
	pub(in crate::ietf::publisher) fn until(&self, key: u64) -> Option<u64> {
		(key == self.end.group && self.end.object > 0).then_some(self.end.object)
	}
}

/// A FETCH resolved against its track, with the group it ends with, none of it read.
pub(super) struct PreparedFetch {
	/// Ends with the newest group it holds, which keys never produced may put short of the
	/// end asked for.
	pub(in crate::ietf::publisher) range: FetchRange,
	/// The end asked for.
	pub(in crate::ietf::publisher) requested: Location,
	/// The track's info, which FETCH_OK describes and whose units stamp the objects.
	pub(in crate::ietf::publisher) info: track::Info,
	/// The range's last group, settled: FETCH_OK says where the answer ends.
	pub(in crate::ietf::publisher) last: group::Consumer,
	/// What found the last group, which can still be arriving on the read it holds.
	pub(in crate::ietf::publisher) feed: FindLast,
	/// Where the groups below the last come from, read only once the stream reaches them.
	pub(in crate::ietf::publisher) below: Option<RangeSource>,
	pub(in crate::ietf::publisher) settled: FetchSettle,
}

pub(super) enum FetchSettle {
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
pub(super) struct PrepareFetch {
	pub(in crate::ietf::publisher) range: FetchRange,
	pub(in crate::ietf::publisher) largest_filter: Option<Filter>,
	pub(in crate::ietf::publisher) joined: bool,
	pub(in crate::ietf::publisher) priority: i8,
	pub(in crate::ietf::publisher) compression: bool,
	/// The whole group, when the request names it. Asking for the group needs nothing from
	/// the track's info, only judging and answering it: a relay's FETCH goes upstream
	/// alongside the request for the info, driven while that resolves.
	pub(in crate::ietf::publisher) ahead: Option<Ahead>,
	pub(in crate::ietf::publisher) info: track::Resolving,
	/// A live join held while the upstream has yet to say where the live edge is.
	edge: Option<Box<track::Subscriber>>,
	state: PrepareFetchState,
}

#[kio::machine(self.state: PrepareFetchState)]
impl PrepareFetch {
	pub(in crate::ietf::publisher) fn new(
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
			edge: None,
			state: PrepareFetchState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		track: &track::Consumer,
	) -> Poll<Result<PreparedFetch, (Error, String)>> {
		let resolved = wait!(Info => {
			if let Some(ahead) = &mut self.ahead {
				ahead.poll(waiter);
			}
			self.info.poll_ok(waiter)
		});
		resolved.map_err(with_reason)?;
		// Judged by what the serving copy holds and can ask for, so not before there is one.
		// A whole group fetched ahead finds its own.
		wait!(Served => match self.ahead {
			Some(_) => Poll::Ready(()),
			None => track.poll_served(waiter),
		});
		let judged: FetchRange = self.judge(track)?;
		let mut find: FindLast =
			FindLast::new(track, judged, self.priority, self.compression, self.ahead.take()).map_err(with_reason)?;
		let (info, range, below, found): (track::Info, FetchRange, Option<RangeSource>, group::Consumer) =
			wait!(Find => find.poll(waiter, track).map(|found| self.found(track, found))).map_err(with_reason)?;
		find.narrow(found.start, self.priority);
		// Parked past every frame, so the group's paced ingest runs on while this waits for
		// its end rather than stalling on a reader that takes nothing.
		let mut past: group::Consumer = found.clone().with_range(u64::MAX..);
		let settled = wait!(Settle => {
			let _ = past.poll_next_frame(waiter);
			poll_settle(&mut self.edge, waiter, track, range, found, self.joined, self.largest_filter.is_some())
		})?;
		Poll::Ready(Ok(PreparedFetch {
			range,
			requested: self.range.end,
			info,
			last: found.clone(),
			feed: find,
			below,
			settled,
		}))
	}

	/// The range as its last group ends it, and where the groups below that one come from.
	pub(in crate::ietf::publisher) fn found(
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
	pub(in crate::ietf::publisher) fn judge(&mut self, track: &track::Consumer) -> Result<FetchRange, (Error, String)> {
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
pub(super) fn fetch_largest(track: &track::Consumer, joined: bool) -> Option<Location> {
	let known = track.is_live() || ends_at_latest(track);
	let has_reported = track.reported_object().is_some();
	match !joined && (known || has_reported) {
		true => held_edge(track).largest,
		false => None,
	}
}

/// Whether the track ended just past its newest group, so nothing newer can arrive.
pub(super) fn ends_at_latest(track: &track::Consumer) -> bool {
	track
		.final_key()
		.is_some_and(|end| Some(end) == track.latest_key().map(|latest| latest + 1))
}

/// Whether every group in `after + 1..=upto` is proven to hold no objects: a whole group this
/// copy holds that finished empty, or a key the publisher declared it never produced. A key
/// this copy knows nothing about, such as one still in flight upstream, is not proof.
/// Declared skip runs are jumped whole, so a peer-chosen gap costs one step per run or group.
pub(super) fn proven_empty(track: &track::Consumer, after: u64, upto: u64) -> bool {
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
pub(super) fn with_reason(err: Error) -> (Error, String) {
	let reason = err.to_string();
	(err, reason)
}

/// A whole-group fetch made before the track's info resolved.
pub(super) enum Ahead {
	Fetching(kio::Pending<track::Fetching>),
	Fetched(Result<group::Consumer, Error>),
}

impl Ahead {
	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) {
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
pub(super) fn poll_settle(
	edge: &mut Option<Box<track::Subscriber>>,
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
	if joined {
		return Poll::Pending;
	}
	// Asked first, to be woken once the copy goes live too, which comes before the edge is known.
	let unknown = track.poll_knows_edge(waiter).is_pending();
	if !track.is_live() {
		return Poll::Pending;
	}
	// A relay's copy asked only for history holds a newest group its upstream never called
	// live: one below the edge finishes, so wait for it as for any older group.
	if !largest_filter && unknown {
		// A lite-07 upstream can answer a history range without knowing the edge, and says no more
		// about it. It always tells a live join.
		if edge.is_none() {
			let join = track.subscribe(track::Subscription::default()).into_inner();
			*edge = Some(Box::new(ready!(join.poll_ok(waiter)).map_err(with_reason)?));
		}
		// Polled for a relay's copy to take the join too.
		if edge.as_mut().is_some_and(|join| !join.knows_edge(waiter)) {
			return Poll::Pending;
		}
	}
	*edge = None;
	let live = held_edge(track);
	let reported = track.reported_frame();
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

pub(super) struct FetchObjectInfo<'a> {
	pub(in crate::ietf::publisher) key: u64,
	pub(in crate::ietf::publisher) object: u64,
	pub(in crate::ietf::publisher) prior: FetchPrior,
	/// The track's Publisher Priority on the wire, which the first object states for all.
	pub(in crate::ietf::publisher) priority: u8,
	pub(in crate::ietf::publisher) inflated: Option<u64>,
	pub(in crate::ietf::publisher) group_gap: Option<u64>,
	/// `None` preserves relayed properties verbatim; `Some(tie)` rewrites/strips `TIMESTAMP_TIE`.
	pub(in crate::ietf::publisher) tie: Option<Option<u64>>,
	pub(in crate::ietf::publisher) version: Version,
	pub(in crate::ietf::publisher) fields: Option<&'a crate::model::object::Fields>,
	/// The draft the track's publisher spoke, which serialized `fields`.
	pub(in crate::ietf::publisher) source: Option<Version>,
}

pub(super) fn fetch_prior(prior: Option<u64>, object: u64) -> Result<FetchPrior, Error> {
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
pub(super) struct FindFetch {
	pub(in crate::ietf::publisher) key: u64,
	pub(in crate::ietf::publisher) skip: u64,
	pub(in crate::ietf::publisher) priority: i8,
	pub(in crate::ietf::publisher) compression: bool,
	/// Held until the group is found, even when the find asks for its own part of the group.
	pub(in crate::ietf::publisher) ahead: Option<Ahead>,
	state: FindFetchState,
}

#[expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")]
pub(super) enum FindFetchState {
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
	pub(in crate::ietf::publisher) fn new(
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

	pub(in crate::ietf::publisher) fn poll(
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

	pub(in crate::ietf::publisher) fn poll_find(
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
///
/// Kept until the range is written: a relay lets go of a copy nobody wants, with the groups below
/// not yet read, and cancels its subscription, which resets a group it was still receiving.
#[expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")]
pub(super) enum FindLast {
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
		reader: Box<track::Subscriber>,
		range: FetchRange,
		compression: bool,
		best: Option<(u64, group::Consumer)>,
		/// The best group parked past every frame, so its paced ingest runs on while a
		/// newer group behind it on the same stream is awaited.
		past: Option<group::Consumer>,
	},
}

impl FindLast {
	pub(in crate::ietf::publisher) fn new(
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
		let subscription = history(from, end, priority, Order::Descending);
		Ok(Self::Opening {
			open: track.subscribe(subscription).into_inner(),
			range,
			compression,
			best: newest,
		})
	}

	/// Ask only for the last group from here on, once found: the groups below are another read's,
	/// which this one's newest first order would otherwise override.
	pub(in crate::ietf::publisher) fn narrow(&mut self, key: u64, priority: i8) {
		if let Self::Reading { reader, .. } = self {
			// Refused once the track ended, when nothing is left to ask.
			let _ = reader.update(history(key, key, priority, Order::Ascending));
		}
	}

	/// Group `key` alone, fetched whole.
	pub(in crate::ietf::publisher) fn whole(
		track: &track::Consumer,
		key: u64,
		priority: i8,
		compression: bool,
	) -> Self {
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

	pub(in crate::ietf::publisher) fn poll(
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
						reader: Box::new(reader),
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
						// A bounded source cannot advance a FETCH whose end is within the range it
						// accounted for. A wider FETCH keeps reading other cached or routed groups.
						if best.is_some() && track.source_ended_through(range.end.group) {
							break false;
						}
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

/// A read of the groups `start..=end` alone.
fn history(start: u64, end: u64, priority: i8, order: Order) -> track::Subscription {
	track::Subscription {
		session: true,
		placed: [(0, start)].into(),
		ranges: vec![track::Range {
			start: track::Start::Time(start),
			end: Some(end),
			priority,
			order,
		}],
		..Default::default()
	}
}

/// Whether the keys from `next` through `end` were never produced: the track ended at
/// `next`, or a declared skip run through `end` reaches back over them.
pub(super) fn tail_skipped(track: &track::Consumer, next: u64, end: u64) -> bool {
	next > end
		|| track.final_key().is_some_and(|last| last <= next)
		|| end
			.checked_add(1)
			.is_some_and(|after| after - next <= track.skipped_below(after))
}

/// What a range does about a group that neither the cache nor any source can serve.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Missing {
	/// Refuse the range: a FETCH answers with an error the requester can act on.
	Refuse,
	/// Serve the rest, with the group marked unknown on the stream: a subscription's fill has
	/// no answer to refuse with, and its live cursor already passed the groups it covers.
	Mark,
}

/// Where a range FETCH's groups below its last come from. Each is read only once the stream
/// wrote the one before it, so a FETCH holds one group at a time however wide its range.
pub(super) enum RangeSource {
	/// The cache held every group of the range when it was answered, or nothing can fill the
	/// ones it misses, each peeked as the stream reaches it: an idle copy's history read
	/// waits on a resume this does not need.
	Cached {
		track: track::Consumer,
		compression: bool,
	},
	/// A history read asking the serving copy for the groups it misses.
	Opening(track::Subscribing, bool),
	Reading(Box<track::Ordered>, bool),
}

impl RangeSource {
	/// The source of the groups in `groups`, or `None` when there are none to read. A copy
	/// with no source to fill a miss from answers a range it does not hold whole as `missing`
	/// says.
	pub(in crate::ietf::publisher) fn new(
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
		let subscription = history(groups.start, groups.end - 1, priority, Order::Ascending);
		Ok(Some(Self::Opening(
			track.subscribe(subscription).into_inner(),
			compression,
		)))
	}

	/// The next group from `next` below `end`, or `None` once there is none.
	pub(in crate::ietf::publisher) fn poll_next(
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
					*self = Self::Reading(Box::new(reader), *compression);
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
