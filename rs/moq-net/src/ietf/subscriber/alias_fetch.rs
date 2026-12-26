use super::*;

pub(super) enum SetupResponse<T> {
	Response(Result<T, Error>),
	Cancelled(Error),
}

/// What a track alias currently refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Alias {
	/// An established subscription. Groups carrying this alias belong to it.
	Active(RequestId),

	/// A subscription we cancelled, whose publisher may still be feeding the alias.
	///
	/// The publisher only stops once our cancellation reaches it, so objects keep arriving
	/// for at least a round trip afterwards. Remembering the alias is what lets us discard
	/// them immediately instead of stalling each one on [`TRACK_ALIAS_TIMEOUT`] and calling
	/// it unknown.
	///
	/// It does not make that window safe, only quiet. A publisher that has processed the
	/// cancellation may reassign the alias, and nothing on a group stream distinguishes the
	/// old subscription's objects from the new one's, so a group still in flight when the
	/// new SUBSCRIBE_OK binds the alias is delivered to the new track. The protocol offers
	/// no way to tell them apart: the alias is the only identifier a group carries, and the
	/// draft permits the reuse as long as the two tracks are not live at once. Cancelling
	/// promptly is what bounds the exposure, since it caps the arrival window at a round
	/// trip rather than leaving it open for the life of the session.
	Retired,

	/// A paused subscription a listing holds: the alias stays its own, but a group carrying
	/// it is refused rather than buffered, since nothing reads the track.
	Paused(RequestId),

	/// A paused subscription resuming, whose REQUEST_UPDATE is not answered yet. Its groups
	/// can overtake the answer, so they wait on it as they would on a SUBSCRIBE_OK.
	Resuming(RequestId),
}

impl Alias {
	/// The subscription holding the alias, if any.
	pub(in crate::ietf::subscriber) fn holder(self) -> Option<RequestId> {
		match self {
			Self::Active(id) | Self::Paused(id) | Self::Resuming(id) => Some(id),
			Self::Retired => None,
		}
	}
}

/// The aliases a remote publisher has bound on this session, plus the cancelled ones we
/// still remember.
#[derive(Default)]
pub(super) struct AliasTable {
	/// No control response can bind another alias once receive draining starts.
	pub(in crate::ietf::subscriber) ended: bool,
	pub(in crate::ietf::subscriber) map: HashMap<u64, Alias>,

	/// Retired aliases in retirement order, so the oldest is forgotten first, each with the
	/// track it served.
	pub(in crate::ietf::subscriber) retired: std::collections::VecDeque<Retired>,
}

/// A tombstoned alias and the full track name its cancelled subscription was for.
pub(super) struct Retired {
	pub(in crate::ietf::subscriber) alias: u64,
	pub(in crate::ietf::subscriber) broadcast: Path,
	pub(in crate::ietf::subscriber) name: String,
}

pub(super) type TrackAliases = kio::Producer<AliasTable>;

pub(super) fn insert_track_alias(aliases: &TrackAliases, alias: u64, request_id: RequestId) -> Result<(), Error> {
	let mut aliases = aliases.write().map_err(|_| {
		// The table is never explicitly closed, and this call holds a producer.
		debug_assert!(false, "alias table closed while binding a live subscription");
		Error::Stream(crate::StreamError::Cancel)
	})?;
	let table = &mut *aliases;

	match table.map.entry(alias) {
		// Our subscription is gone, so the publisher is free to point the alias somewhere
		// new. Reclaiming it also drops the tombstone early, which reopens the window
		// described on `Alias::Retired`: a group from the old subscription arriving after
		// this lands is indistinguishable from one for the new track.
		Entry::Occupied(mut entry) if *entry.get() == Alias::Retired => {
			entry.insert(Alias::Active(request_id));
			table.retired.retain(|retired| retired.alias != alias);
			Ok(())
		}
		Entry::Occupied(mut entry) if entry.get().holder() == Some(request_id) => {
			entry.insert(Alias::Active(request_id));
			Ok(())
		}
		Entry::Occupied(_) => Err(Error::Duplicate),
		Entry::Vacant(entry) => {
			entry.insert(Alias::Active(request_id));
			Ok(())
		}
	}
}

/// Whether an error means the peer broke the protocol, as opposed to a stream or
/// transport failing on its own.
///
/// Only the former justifies taking the whole session down. An encode error is ours,
/// not the peer's: we cannot ask it to answer for a message we failed to write.
pub(in crate::ietf) fn is_protocol_violation(err: &Error) -> bool {
	matches!(
		err,
		Error::Decode(_)
			| Error::BoundsExceeded(_)
			| Error::WrongSize
			| Error::ProtocolViolation
			| Error::UnexpectedMessage
			| Error::UnexpectedStream
	)
}

/// Move `alias` to `to` (paused, resuming, or active again), unless another subscription
/// than `request_id` holds it.
pub(super) fn rebind_track_alias(aliases: &TrackAliases, alias: u64, request_id: RequestId, to: Alias) {
	let Ok(mut aliases) = aliases.write() else {
		return;
	};
	if let Some(held) = aliases.map.get_mut(&alias)
		&& held.holder() == Some(request_id)
	{
		*held = to;
	}
}

/// Retire an alias, so groups still in flight for it are dropped promptly rather than
/// reported as unknown.
///
/// Only retires an alias that still belongs to this request: a later subscription may
/// already have reclaimed it, and that binding outranks a departing owner.
pub(super) fn retire_track_alias(
	aliases: &TrackAliases,
	alias: u64,
	request_id: RequestId,
	broadcast: &Path,
	name: &str,
) {
	let Ok(mut aliases) = aliases.write() else {
		return;
	};
	let table = &mut *aliases;

	if table.map.get(&alias).and_then(|held| held.holder()) != Some(request_id) {
		return;
	}

	table.map.insert(alias, Alias::Retired);
	table.retired.push_back(Retired {
		alias,
		broadcast: broadcast.clone(),
		name: name.to_owned(),
	});

	while table.retired.len() > RETIRED_ALIAS_CAPACITY {
		let oldest = table.retired.pop_front().expect("non-empty above the capacity");
		// Only forget an entry that is still a tombstone. A reclaimed alias is live again
		// and its own retirement is queued separately.
		if table.map.get(&oldest.alias) == Some(&Alias::Retired) {
			table.map.remove(&oldest.alias);
		}
	}
}

/// Forget the tombstones of a track we are subscribing to again.
///
/// The publisher may answer the new SUBSCRIBE with the alias it used before (draft-22
/// section 3.1.3), and the first group can overtake that SUBSCRIBE_OK. Without its
/// tombstone the alias reads as unknown, so that group waits on the binding instead of
/// being dropped as a straggler. Other tracks' tombstones stay, so their stragglers are
/// still dropped at once.
pub(super) fn forget_retired_track(aliases: &TrackAliases, broadcast: &Path, name: &str) {
	let Ok(mut aliases) = aliases.write() else {
		return;
	};
	let table = &mut *aliases;

	table.retired.retain(|retired| {
		if retired.broadcast != *broadcast || retired.name != name {
			return true;
		}
		if table.map.get(&retired.alias) == Some(&Alias::Retired) {
			table.map.remove(&retired.alias);
		}
		false
	});
}

#[derive(Default)]
pub(super) struct State {
	/// Clean ends keep their request streams until the driver drains datagrams received with them.
	pub(in crate::ietf::subscriber) datagram_ends: Option<kio::Producer<()>>,
	pub(in crate::ietf::subscriber) datagram_requests:
		HashMap<tracks::TrackKey, (std::sync::Arc<()>, crate::datagram::Request)>,
	// Each active subscription
	pub(in crate::ietf::subscriber) subscribes: HashMap<RequestId, TrackState>,

	// Joining FETCH request ids, mapped to the SUBSCRIBE they name.
	pub(in crate::ietf::subscriber) fetches: HashMap<RequestId, FillRequest>,

	// Group FETCH request ids, filling a cache miss.
	pub(in crate::ietf::subscriber) group_fetches: HashMap<RequestId, kio::Producer<GroupFetch>>,

	// Track aliases chosen by the remote publisher.
	pub(in crate::ietf::subscriber) aliases: TrackAliases,

	// Each broadcast created by a PUBLISH_NAMESPACE message.
	pub(in crate::ietf::subscriber) broadcasts: HashMap<Path, BroadcastState>,

	// Names each advertisement the peer makes, so one that a newer advertisement of the
	// same namespace replaced cannot overwrite it.
	pub(in crate::ietf::subscriber) next_advert: u64,

	// The auth epoch whose limit `broadcasts` last gave places back to.
	pub(in crate::ietf::subscriber) limit_epoch: u64,

	// Copies nobody subscribes to, kept for the linger with no subscription upstream:
	// a session ending ends them too.
	pub(in crate::ietf::subscriber) lingering: HashMap<u64, track::Producer>,
	pub(in crate::ietf::subscriber) next_lingering: u64,

	// The peer refused a REQUEST_UPDATE changing a subscription's range, which ended the
	// subscription, so none is sent again: a wider range takes a new SUBSCRIBE.
	pub(in crate::ietf::subscriber) refuses_ranges: bool,
}

impl State {
	/// End every active subscription with the error that ended the session.
	///
	/// Active receive tasks abort their own groups. Abort any head waiting for its
	/// tail here, along with the track. Ordinary unsubscribe removes its entry.
	pub(in crate::ietf::subscriber) fn abort(&mut self, err: &Error) {
		let _ = self.datagram_ends.take();
		for (_, (_, request)) in self.datagram_requests.drain() {
			request.reject(err.clone());
		}
		for (_, mut track) in self.subscribes.drain() {
			if let Some(request) = track.pending.take() {
				request.reject(err.clone());
			}
			if let Some(datagrams) = track.datagram {
				datagrams.abort(err.clone());
			}
			if let Some(producer) = track.producer {
				let _ = producer.abort(err.clone());
			}
			if let Ok(mut fill) = track.fill.write() {
				fill.abort(err.clone());
			}
		}
		for (_, producer) in self.lingering.drain() {
			let _ = producer.abort(err.clone());
		}
	}
}

impl Drop for State {
	fn drop(&mut self) {
		// The session dispatcher owns this state and can be dropped at any await. A
		// session that ended with an error already aborted these with it; what
		// remains was cancelled with the dispatcher, which ends the session: a route replacing
		// it continues what these copies closed short.
		self.abort(&SessionError::Cancel.into());
	}
}

/// The head of a joined group, delivered on the subscription's fill fetch stream.
///
/// Draft-22's current-group join (section 3.5) splits one group across two streams: the
/// fill carries the objects already published when we subscribed, and the subscription
/// carries everything after them. The model has one producer per group, so the fill owns it
/// while it writes the head and hands it over here for the live tail to append to.
///
/// A publisher that promises a fill and never delivers one costs only the fill's own stream
/// and the group it heads: the tail waiting on it ends with the subscription, and a resumed
/// copy goes live once a group past the answer's Largest arrives, head or not.
pub(super) enum Fill {
	/// Requested, waiting on SUBSCRIBE_OK: it declares the timescale the fill's own object
	/// timestamps are in, and the fetch stream can arrive before it does.
	Requested,

	/// Ready to be served, in these timestamp units.
	Serving(Option<Timescale>),

	/// A fetch stream is writing the head. A second one answers no request of ours.
	Active,

	/// The head is written: `key` holds objects up to but excluding `next`, and its
	/// producer is waiting for the live tail to claim it.
	///
	/// The tail is what ends the group, and a publisher serving the subscription's range
	/// opens a stream for it even when the group ended at the join point, since that empty
	/// stream is how the group ends. One that opens none instead leaves this head unfinished
	/// until the publisher ends the subscription: TRACK_ENDED publishes it, and any other
	/// end cancels it.
	///
	/// Nothing shorter is safe to infer. A later group arriving looks like proof that no
	/// tail is coming, but streams are independent: the tail's own can still be behind it.
	/// Finishing the head on that guess drops the tail when it lands.
	Ready {
		key: u64,
		next: u64,
		producer: group::Producer,
	},

	/// No head is coming, and none is owed: none was requested, or the tail already claimed
	/// it. A subgroup stream starting mid-group then stands alone, since only a requested
	/// head says where its group begins.
	Done,

	/// We stopped reading the subscription. The copy outlives it for a rejoin, whose own
	/// streams can overtake the publisher's reset of these, so one still opening a group or
	/// writing its head stops and lets the group go.
	Cancelled,

	/// The head of `key` was requested and is never coming: the fill was refused,
	/// failed, or ended without it. That group's mid-group stream has a hole at the front,
	/// so it gets dropped whether it arrives before this settles or after, which degrades
	/// the join to the next group boundary.
	Failed { key: u64 },

	/// The publisher ended the track, so no tail is coming. Unlike
	/// [`Fill::Done`], a head still being written is the whole group once it lands: a
	/// draft-18 joining FETCH is not in PUBLISH_DONE's Stream Count, so the settle can
	/// end before it does.
	Ended,
}

impl Fill {
	/// Whether a head might still arrive or is waiting to be claimed, which is what makes a
	/// subgroup stream worth peeking before its group is created.
	pub(in crate::ietf::subscriber) fn outstanding(&self) -> bool {
		!matches!(self, Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended)
	}

	/// No head is coming for the fill whose Largest Group is `largest`, which is the group
	/// it would have headed. Without one, the fill was owed nothing.
	pub(in crate::ietf::subscriber) fn failed(largest: Option<u64>) -> Self {
		match largest {
			Some(key) => Fill::Failed { key },
			None => Fill::Done,
		}
	}

	/// Whether a stream for `key` starting mid-group is missing the head it was owed.
	pub(in crate::ietf::subscriber) fn headless(&self, key: u64) -> bool {
		matches!(*self, Fill::Failed { key: s } if s == key)
	}

	/// Take the head for `key`, if this is one and it ends where the tail begins.
	///
	/// `start` is the Object ID the tail stream starts at, or `None` for a tail with no
	/// objects of its own, which takes the head whatever it ends at.
	pub(in crate::ietf::subscriber) fn claim(
		&mut self,
		key: u64,
		start: Option<u64>,
		timed: bool,
	) -> Result<Option<(group::Producer, u64)>, Error> {
		match *self {
			Fill::Ready { key: s, next, .. } if s == key => {
				let mismatch = match timed {
					true => start.is_some_and(|start| start < next),
					false => start.is_some_and(|start| start != next),
				};
				if mismatch {
					// A head that stops somewhere other than where the tail starts leaves a
					// hole the model cannot express, so neither half of the group is usable.
					tracing::warn!(key, next, start, "the fill does not meet the live tail");
					self.cancel();
					return Err(Error::Stream(crate::StreamError::NotSupported));
				}
			}
			Fill::Cancelled => return Err(Error::Stream(crate::StreamError::Cancel)),
			// Nothing of ours: no head at all, or one for another group whose own tail may
			// still claim it.
			_ => return Ok(None),
		}

		match std::mem::replace(self, Fill::Done) {
			Fill::Ready { producer, next, .. } => Ok(Some((producer, next))),
			// Unreachable: the match above proved it is Ready.
			_ => Ok(None),
		}
	}

	/// A GROUP_FIN in the head proves that no live tail is needed. A fill ending below
	/// Largest Group finishes that earlier group but still owes the head of Largest.
	pub(in crate::ietf::subscriber) fn settle(self, largest: Option<u64>) -> Result<Self, Error> {
		let Self::Ready { key, next, producer } = self else {
			return Ok(Self::failed(largest));
		};
		let earlier = largest.is_some_and(|largest| key < largest);
		if earlier || producer.handle().group_fin().is_some() {
			finish_group(crate::recv::Group::new(producer))?;
			return Ok(if earlier { Self::failed(largest) } else { Self::Done });
		}
		Ok(Self::Ready { key, next, producer })
	}

	/// Install the head a finished fetch stream produced.
	///
	/// [`Fill::Cancelled`] and [`Fill::Ended`] are terminal: the subscription ended while the
	/// head was being written, and its teardown could not reach a producer the fetch stream
	/// still owned. Settle the head as that teardown would have rather than installing it
	/// for a tail that is never coming, or it outlives the subscription unfinished.
	/// [`Fill::Failed`] is too: its request failed while the stream was still writing, and
	/// a tail that arrived meanwhile was already dropped as headless.
	pub(in crate::ietf::subscriber) fn install(&mut self, head: Fill) {
		let mut head = head;
		match self {
			Fill::Done | Fill::Cancelled | Fill::Failed { .. } => head.cancel(),
			Fill::Ended => head.release(),
			_ => *self = head,
		}
	}

	/// Release a head nothing claimed, publishing the objects it did carry.
	///
	/// The tail is what normally ends the group, so this is the fallback for when none is
	/// coming: the publisher ended the track, or the tail that arrived could not be
	/// stitched. Finishing rather than aborting, because the head is a valid prefix of the
	/// group: it starts at the group's first object and has no holes.
	pub(in crate::ietf::subscriber) fn release(&mut self) {
		if let Fill::Ready { producer, .. } = std::mem::replace(self, Fill::Done) {
			#[expect(deprecated, reason = "a head without its tail has no known end")]
			let _ = producer.finish();
		}
	}

	/// The publisher ended the track: release the head, and any still being written when it
	/// lands.
	///
	/// Only TRACK_ENDED, since any other end, such as SUBSCRIPTION_ENDED, leaves the group
	/// open upstream and so [`Self::abort`]s the head instead.
	///
	/// [`Fill::Failed`] stays: a joining FETCH is not in PUBLISH_DONE's Stream Count, so its
	/// head can land after the end, and the tail it owed may already have been dropped.
	/// Releasing that head would publish a cut group as complete.
	pub(in crate::ietf::subscriber) fn end(&mut self) {
		if matches!(self, Fill::Failed { .. }) {
			return;
		}
		self.release();
		*self = Fill::Ended;
	}

	/// Abort a head nothing claimed because we stopped reading, not because its group ended.
	///
	/// The group may still be open upstream, so finishing it would cut it short for good: a
	/// rejoin could not replace the cached group, and its readers would see it end early.
	/// A clean end already settled the head, so [`Fill::Ended`] stays. So does
	/// [`Fill::Failed`], so a tail still opening on this fill is dropped as headless.
	pub(in crate::ietf::subscriber) fn cancel(&mut self) {
		self.abort(Error::Stream(crate::StreamError::Cancel));
	}

	/// [`Self::cancel`], with `err` as the reason the head was cut short.
	pub(in crate::ietf::subscriber) fn abort(&mut self, err: Error) {
		match std::mem::replace(self, Fill::Done) {
			Fill::Ready { producer, .. } => {
				let _ = producer.handle().abort(err);
			}
			Fill::Ended => *self = Fill::Ended,
			Fill::Failed { key } => *self = Fill::Failed { key },
			_ => {}
		}
	}

	/// [`Self::cancel`] with the subscription itself, so its streams still arriving stop too.
	/// A clean end stays [`Fill::Ended`], which already settled them.
	pub(in crate::ietf::subscriber) fn stop(&mut self) {
		self.cancel();
		if !matches!(self, Fill::Ended) {
			*self = Fill::Cancelled;
		}
	}
}

#[derive(Clone, Copy)]
pub(super) enum FillRequest {
	Joining(RequestId),
	Update(RequestId),
}

impl FillRequest {
	pub(in crate::ietf::subscriber) fn subscription(self) -> RequestId {
		match self {
			Self::Joining(id) | Self::Update(id) => id,
		}
	}
}

/// Cancelling a fill handler releases tails parked on its unfinished head.
pub(super) struct Filling(pub(in crate::ietf) kio::Producer<Fill>);

impl Drop for Filling {
	fn drop(&mut self) {
		if let Ok(mut fill) = self.0.write()
			&& matches!(*fill, Fill::Active)
		{
			fill.cancel();
		}
	}
}

/// A standalone FETCH of a run of groups, from FETCH_OK to its fetch stream.
pub(in crate::ietf) enum GroupFetch {
	/// Waiting on FETCH_OK, which the fetch stream can overtake.
	Pending,
	/// FETCH_OK settled what the answer covers, waiting for the fetch stream to write it.
	Ready(RangeFetch),
	/// A fetch stream is writing the run, and the group it is writing, if any.
	Receiving(Option<group::Handle>),
	/// The request gave up on the run, so its fetch stream stops.
	Cancelled,
	/// The run is written or failed.
	Done,
}

/// What FETCH_OK settled about a range FETCH, for the fetch stream writing its groups.
pub(in crate::ietf) struct RangeFetch {
	pub(in crate::ietf::subscriber) fill: std::sync::Arc<track::FillGroups>,
	pub(in crate::ietf::subscriber) timing: Option<Timescale>,
	/// The first group requested.
	pub(in crate::ietf::subscriber) first: u64,
	/// The last group the answer covers.
	pub(in crate::ietf::subscriber) last: u64,
	/// The first Object ID requested in `first`, which its producer starts at.
	pub(in crate::ietf::subscriber) start: u64,
	/// The exclusive last Object ID of `last`, when FETCH_OK's End Location falls inside it.
	pub(in crate::ietf::subscriber) end: Option<u64>,
	/// Largest Object bounds this draft-23 answer to a whole-group request.
	pub(in crate::ietf::subscriber) require_group_end: bool,
}

/// The groups one fetch stream writes into its fill, a group at a time.
pub(super) struct RangeWriter {
	pub(in crate::ietf::subscriber) fetch: RangeFetch,
	pub(in crate::ietf::subscriber) slot: kio::Producer<GroupFetch>,
	/// The group being written, with its producer unless its objects are read past.
	pub(in crate::ietf::subscriber) current: Option<(u64, Option<crate::recv::Group>)>,
	/// Leading objects in the current group to skip before writing into `producer`, used when
	/// a timed FETCH starts at wire Object ID 0 for a non-zero model frame ordinal.
	pub(in crate::ietf::subscriber) skip_frames: u64,
	/// The current group skipped frames, so its first written object's ID is where its copy starts.
	pub(in crate::ietf::subscriber) rebase: bool,
	/// The first group not opened yet.
	pub(in crate::ietf::subscriber) next: u64,
}

impl RangeWriter {
	pub(in crate::ietf::subscriber) fn new(fetch: RangeFetch, slot: kio::Producer<GroupFetch>) -> Self {
		Self {
			next: fetch.first,
			fetch,
			slot,
			current: None,
			skip_frames: 0,
			rebase: false,
		}
	}

	/// Take an End of Range through Object `at` of group `key`. The entry after it names a
	/// later group, since nothing can continue the range's own, so the range's Locations
	/// end every group they reach: those never produced when `nonexistent`, else refused
	/// for now. A group already being written ends whole at a suffix never produced, and
	/// fails at any other.
	pub(in crate::ietf::subscriber) fn end_range(&mut self, key: u64, at: u64, nonexistent: bool) -> Result<(), Error> {
		let current = self.key() == Some(key);
		if (key < self.next && !current) || key > self.fetch.last || self.bound(key).is_some_and(|end| at >= end) {
			tracing::warn!(key, "an End of Range is out of order or past FETCH_OK's End Location");
			return Err(Error::ProtocolViolation);
		}
		if current && !nonexistent {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}
		self.finish()?;
		if !current {
			let fill = &self.fetch.fill;
			match nonexistent {
				true => fill.skip_groups(self.next..key + 1),
				false => fill.refuse_groups(self.next..key + 1, Error::Stream(crate::StreamError::NotFound)),
			}
			self.next = key + 1;
		}
		Ok(())
	}

	/// The group being written.
	pub(in crate::ietf::subscriber) fn key(&self) -> Option<u64> {
		self.current.as_ref().map(|(key, _)| *key)
	}

	/// The current group's producer, `None` while its objects are read past.
	pub(in crate::ietf::subscriber) fn producer(&mut self) -> Option<&mut crate::recv::Group> {
		self.current.as_mut()?.1.as_mut()
	}

	/// The exclusive Object ID bounding group `key`, if FETCH_OK's End Location falls
	/// inside it.
	pub(in crate::ietf::subscriber) fn bound(&self, key: u64) -> Option<u64> {
		self.fetch.end.filter(|_| key == self.fetch.last)
	}

	/// Finish the current group and open group `key`, returning the first Object ID it
	/// starts at. The keys between them do not exist. A group cached since it was asked
	/// is read past, as is a datagram, which a stream track never holds.
	pub(in crate::ietf::subscriber) fn open(&mut self, key: u64, datagram: bool) -> Result<u64, Error> {
		if key < self.next || key > self.fetch.last {
			tracing::warn!(
				key,
				"a group fetch's group is out of order or past FETCH_OK's End Location"
			);
			return Err(Error::ProtocolViolation);
		}
		self.finish()?;
		let fill = &self.fetch.fill;
		fill.drop_groups(self.next..key);
		self.next = key + 1;

		let wire_start = match key == self.fetch.first {
			true => self.fetch.start,
			false => 0,
		};
		let frame_start = fill.frame_start(key);
		self.skip_frames = frame_start.saturating_sub(wire_start);
		self.rebase = self.skip_frames > 0;
		let producer = match datagram {
			true => {
				tracing::debug!(key, "dropping a datagram group from a fetch");
				fill.drop_groups(key..key + 1);
				None
			}
			// None once delivered since it was asked: this fetch's copy is a duplicate.
			false => fill.accept(key, None)?.map(crate::recv::Group::new),
		};
		if let Some(producer) = &producer {
			let handle = producer.handle().clone();
			if let Ok(mut state) = self.slot.write()
				&& matches!(*state, GroupFetch::Receiving(_))
			{
				*state = GroupFetch::Receiving(Some(handle));
			}
		}
		self.current = Some((key, producer));
		let rebase = self.rebase;
		if let Some(producer) = self.producer() {
			// The objects keep the frame indices they have in the group rather than restarting at 0.
			producer.start_at(frame_start)?;
			// Until the first kept object names where the copy starts, it serves no FETCH.
			producer.set_wire(Self::wire(frame_start == 0, wire_start, !rebase))?;
		}
		Ok(wire_start)
	}

	/// The wire state of a copy whose first object is at Object ID `id`.
	pub(in crate::ietf::subscriber) fn wire(first_object: bool, id: u64, fetchable: bool) -> group::Wire {
		group::Wire {
			sparse: false,
			first_object,
			first_id: id,
			extensions: true,
			has_end: true,
			hole: (!fetchable).then_some(0),
			last: None,
		}
	}

	/// Record `id` as the first Object ID the current group keeps, once its skipped frames end.
	pub(in crate::ietf::subscriber) fn retain(&mut self, id: u64) -> Result<(), Error> {
		if !std::mem::take(&mut self.rebase) {
			return Ok(());
		}
		match self.producer() {
			// Frames were skipped, so the copy never starts at the group's head.
			Some(producer) => producer.set_wire(Self::wire(false, id, true)),
			None => Ok(()),
		}
	}

	/// Finish the current group: its objects end where the next group's begin. The slot
	/// stays locked meanwhile, so an abandoning request never aborts a group as it finishes.
	pub(in crate::ietf::subscriber) fn finish(&mut self) -> Result<(), Error> {
		let Self { slot, current, .. } = self;
		let mut state = slot.write().ok();
		if let Some(state) = state.as_mut()
			&& matches!(**state, GroupFetch::Receiving(_))
		{
			**state = GroupFetch::Receiving(None);
		}
		Self::close_group(current)
	}

	/// Finish the current group, with the slot already settled.
	pub(in crate::ietf::subscriber) fn close_group(
		current: &mut Option<(u64, Option<crate::recv::Group>)>,
	) -> Result<(), Error> {
		match current.take() {
			Some((_, Some(producer))) => finish_group(producer),
			_ => Ok(()),
		}
	}

	/// Settle the run once its stream ends: the groups after the last one written do not
	/// exist, except that the last group bounded by an object may still hold later objects.
	/// A failed stream aborts the group it was writing and refuses the rest for now: as this
	/// side's cache policy when the transport evicted it here (`evicted`), else as the peer's reset.
	pub(in crate::ietf::subscriber) fn settle(&mut self, res: Result<(), Error>, evicted: bool) -> Result<(), Error> {
		let fill = self.fetch.fill.clone();
		let end = self.fetch.last + 1;
		let res = match res {
			Ok(()) => Self::close_group(&mut self.current),
			Err(err) => {
				if let Some((_, Some(producer))) = self.current.take() {
					match evicted {
						true => producer.evict(),
						false => {
							let _ = producer.abort(err.clone());
						}
					}
				}
				Err(err)
			}
		};
		match res {
			Ok(()) => {
				match self.fetch.end {
					Some(_) if self.next < end => {
						fill.drop_groups(self.next..self.fetch.last);
						fill.reject_groups(self.fetch.last..end, Error::Stream(crate::StreamError::NotFound));
					}
					_ => fill.drop_groups(self.next..end),
				}
				Ok(())
			}
			Err(err) => {
				// As for a subgroup object: the track is malformed, not just this fetch.
				if matches!(err, Error::MalformedTrack) {
					let _ = track::TrackState::abort(&fill.track(), Error::MalformedTrack);
				}
				fill.refuse_groups(self.next..end, err.clone());
				Err(err)
			}
		}
	}
}

/// A group FETCH's entry in [`State::group_fetches`], removed when its request ends.
pub(super) struct GroupFetchEntry {
	state: Lock<crate::util::SendCell<State>>,
	pub(in crate::ietf::subscriber) fetch_id: RequestId,
	pub(in crate::ietf::subscriber) slot: kio::Producer<GroupFetch>,
}

impl GroupFetchEntry {
	pub(in crate::ietf::subscriber) fn new(
		state: &Lock<crate::util::SendCell<State>>,
		fetch_id: RequestId,
		slot: kio::Producer<GroupFetch>,
	) -> Self {
		state.lock().group_fetches.insert(fetch_id, slot.clone());
		Self {
			state: state.clone(),
			fetch_id,
			slot,
		}
	}
}

impl Drop for GroupFetchEntry {
	fn drop(&mut self) {
		self.state.lock().group_fetches.remove(&self.fetch_id);
		// A fetch stream that overtook a refused or unserved FETCH_OK holds its own clone
		// of the slot, so only closing it wakes that stream.
		let _ = self.slot.close();
	}
}

/// What a SUBSCRIBE_OK told us about the track it accepted.
pub(super) struct Accepted {
	/// The Track Alias the publisher bound to this subscription.
	pub(in crate::ietf::subscriber) alias: u64,

	/// The Track Properties it declared.
	pub(in crate::ietf::subscriber) properties: ietf::Properties,

	/// The largest Location in the track, absent when it has no content yet. That absence
	/// is what says a fill we asked for is owed nothing.
	pub(in crate::ietf::subscriber) largest: Option<ietf::Location>,
}
