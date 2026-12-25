use crate::driver::Transport;
use crate::transport::poll::Session as _;
use std::{
	collections::{HashMap, hash_map::Entry},
	task::{Poll, ready},
	time::Duration,
};

use crate::{
	Error, Path, SessionError, Timescale, broadcast,
	coding::{Decode, DecodeError, Decoder, Reader, Stream, StreamCodes as _, Writer},
	frame, group,
	ietf::{self, Control, FetchType, Filter, GroupOrder, RequestId},
	origin, track,
	util::{TaskSet, Tasks},
};

use super::{
	Message, Version, cluster, error::request, group::ObjectExtensionsLength, peer, request_update, token::RequestToken,
};
use crate::tail::{Reading, Settle, Tail};
use crate::util::Later;

use kio::Lock;

mod namespaces;
pub(super) use namespaces::Namespaces;
mod datagrams;
mod tracks;
use datagrams::{Requested, Shared};

const TRACK_ALIAS_TIMEOUT: Duration = Duration::from_secs(1);

/// How many cancelled aliases to remember. Objects keep arriving for about a round trip
/// after we cancel, so a handful covers the window, while the cap keeps a long session with
/// heavy subscription churn from accumulating tombstones for its whole lifetime.
///
/// The bound is a count rather than a deadline, which is what keeps eviction synchronous
/// with retirement instead of needing a timer to sweep expired entries. The trade is that a
/// session cancelling more than this many distinct aliases inside one round trip evicts a
/// tombstone whose objects are still arriving; those groups fall back to the unknown-alias
/// wait, which is the old behavior rather than a new failure.
const RETIRED_ALIAS_CAPACITY: usize = 64;

/// Distinguish a peer's answer from a local terminal that still owes cancellation.
enum SetupResponse<T> {
	Response(Result<T, Error>),
	Cancelled(Error),
}

/// What a track alias currently refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Alias {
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
	fn holder(self) -> Option<RequestId> {
		match self {
			Self::Active(id) | Self::Paused(id) | Self::Resuming(id) => Some(id),
			Self::Retired => None,
		}
	}
}

/// The aliases a remote publisher has bound on this session, plus the cancelled ones we
/// still remember.
#[derive(Default)]
struct AliasTable {
	/// No control response can bind another alias once receive draining starts.
	ended: bool,
	map: HashMap<u64, Alias>,

	/// Retired aliases in retirement order, so the oldest is forgotten first, each with the
	/// track it served.
	retired: std::collections::VecDeque<Retired>,
}

/// A tombstoned alias and the full track name its cancelled subscription was for.
struct Retired {
	alias: u64,
	broadcast: Path,
	name: String,
}

type TrackAliases = kio::Producer<AliasTable>;

fn insert_track_alias(aliases: &TrackAliases, alias: u64, request_id: RequestId) -> Result<(), Error> {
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
pub(super) fn is_protocol_violation(err: &Error) -> bool {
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
fn rebind_track_alias(aliases: &TrackAliases, alias: u64, request_id: RequestId, to: Alias) {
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
fn retire_track_alias(aliases: &TrackAliases, alias: u64, request_id: RequestId, broadcast: &Path, name: &str) {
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
fn forget_retired_track(aliases: &TrackAliases, broadcast: &Path, name: &str) {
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
struct State {
	/// Clean ends keep their request streams until the driver drains datagrams received with them.
	datagram_ends: Option<kio::Producer<()>>,
	datagram_requests: HashMap<tracks::TrackKey, (std::sync::Arc<()>, crate::datagram::Request)>,
	// Each active subscription
	subscribes: HashMap<RequestId, TrackState>,

	// Joining FETCH request ids, mapped to the SUBSCRIBE they name.
	fetches: HashMap<RequestId, FillRequest>,

	// Group FETCH request ids, filling a cache miss.
	group_fetches: HashMap<RequestId, kio::Producer<GroupFetch>>,

	// Track aliases chosen by the remote publisher.
	aliases: TrackAliases,

	// Each broadcast created by a PUBLISH_NAMESPACE message.
	broadcasts: HashMap<Path, BroadcastState>,

	// Names each advertisement the peer makes, so one that a newer advertisement of the
	// same namespace replaced cannot overwrite it.
	next_advert: u64,

	// The auth epoch whose limit `broadcasts` last gave places back to.
	limit_epoch: u64,

	// Copies nobody subscribes to, kept for the linger with no subscription upstream:
	// a session ending ends them too.
	lingering: HashMap<u64, track::Producer>,
	next_lingering: u64,

	// The peer refused a REQUEST_UPDATE changing a subscription's range, which ended the
	// subscription, so none is sent again: a wider range takes a new SUBSCRIBE.
	refuses_ranges: bool,
}

impl State {
	/// End every active subscription with the error that ended the session.
	///
	/// Active receive tasks abort their own groups. Abort any head waiting for its
	/// tail here, along with the track. Ordinary unsubscribe removes its entry.
	fn abort(&mut self, err: &Error) {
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
enum Fill {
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
	fn outstanding(&self) -> bool {
		!matches!(self, Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended)
	}

	/// No head is coming for the fill whose Largest Group is `largest`, which is the group
	/// it would have headed. Without one, the fill was owed nothing.
	fn failed(largest: Option<u64>) -> Self {
		match largest {
			Some(key) => Fill::Failed { key },
			None => Fill::Done,
		}
	}

	/// Whether a stream for `key` starting mid-group is missing the head it was owed.
	fn headless(&self, key: u64) -> bool {
		matches!(*self, Fill::Failed { key: s } if s == key)
	}

	/// Take the head for `key`, if this is one and it ends where the tail begins.
	///
	/// `start` is the Object ID the tail stream starts at, or `None` for a tail with no
	/// objects of its own, which takes the head whatever it ends at.
	fn claim(&mut self, key: u64, start: Option<u64>, timed: bool) -> Result<Option<(group::Producer, u64)>, Error> {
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
	fn settle(self, largest: Option<u64>) -> Result<Self, Error> {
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
	fn install(&mut self, head: Fill) {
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
	fn release(&mut self) {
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
	fn end(&mut self) {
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
	fn cancel(&mut self) {
		self.abort(Error::Stream(crate::StreamError::Cancel));
	}

	/// [`Self::cancel`], with `err` as the reason the head was cut short.
	fn abort(&mut self, err: Error) {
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
	fn stop(&mut self) {
		self.cancel();
		if !matches!(self, Fill::Ended) {
			*self = Fill::Cancelled;
		}
	}
}

#[derive(Clone, Copy)]
enum FillRequest {
	Joining(RequestId),
	Update(RequestId),
}

impl FillRequest {
	fn subscription(self) -> RequestId {
		match self {
			Self::Joining(id) | Self::Update(id) => id,
		}
	}
}

/// Cancelling a fill handler releases tails parked on its unfinished head.
struct Filling(kio::Producer<Fill>);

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
enum GroupFetch {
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
struct RangeFetch {
	fill: std::sync::Arc<track::FillGroups>,
	timing: Option<Timescale>,
	/// The first group requested.
	first: u64,
	/// The last group the answer covers.
	last: u64,
	/// The first Object ID requested in `first`, which its producer starts at.
	start: u64,
	/// The exclusive last Object ID of `last`, when FETCH_OK's End Location falls inside it.
	end: Option<u64>,
	/// Largest Object bounds this draft-23 answer to a whole-group request.
	require_group_end: bool,
}

/// The groups one fetch stream writes into its fill, a group at a time.
struct RangeWriter {
	fetch: RangeFetch,
	slot: kio::Producer<GroupFetch>,
	/// The group being written, with its producer unless its objects are read past.
	current: Option<(u64, Option<crate::recv::Group>)>,
	/// Leading objects in the current group to skip before writing into `producer`, used when
	/// a timed FETCH starts at wire Object ID 0 for a non-zero model frame ordinal.
	skip_frames: u64,
	/// The current group skipped frames, so its first written object's ID is where its copy starts.
	rebase: bool,
	/// The first group not opened yet.
	next: u64,
}

impl RangeWriter {
	fn new(fetch: RangeFetch, slot: kio::Producer<GroupFetch>) -> Self {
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
	fn end_range(&mut self, key: u64, at: u64, nonexistent: bool) -> Result<(), Error> {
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
	fn key(&self) -> Option<u64> {
		self.current.as_ref().map(|(key, _)| *key)
	}

	/// The current group's producer, `None` while its objects are read past.
	fn producer(&mut self) -> Option<&mut crate::recv::Group> {
		self.current.as_mut()?.1.as_mut()
	}

	/// The exclusive Object ID bounding group `key`, if FETCH_OK's End Location falls
	/// inside it.
	fn bound(&self, key: u64) -> Option<u64> {
		self.fetch.end.filter(|_| key == self.fetch.last)
	}

	/// Finish the current group and open group `key`, returning the first Object ID it
	/// starts at. The keys between them do not exist. A group cached since it was asked
	/// is read past, as is a datagram, which a stream track never holds.
	fn open(&mut self, key: u64, datagram: bool) -> Result<u64, Error> {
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
	fn wire(first_object: bool, id: u64, fetchable: bool) -> group::Wire {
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
	fn retain(&mut self, id: u64) -> Result<(), Error> {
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
	fn finish(&mut self) -> Result<(), Error> {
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
	fn close_group(current: &mut Option<(u64, Option<crate::recv::Group>)>) -> Result<(), Error> {
		match current.take() {
			Some((_, Some(producer))) => finish_group(producer),
			_ => Ok(()),
		}
	}

	/// Settle the run once its stream ends: the groups after the last one written do not
	/// exist, except that the last group bounded by an object may still hold later objects.
	/// A failed stream aborts the group it was writing and refuses the rest for now: as this
	/// side's cache policy when the transport evicted it here (`evicted`), else as the peer's reset.
	fn settle(&mut self, res: Result<(), Error>, evicted: bool) -> Result<(), Error> {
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
struct GroupFetchEntry {
	state: Lock<crate::util::SendCell<State>>,
	fetch_id: RequestId,
	slot: kio::Producer<GroupFetch>,
}

impl GroupFetchEntry {
	fn new(state: &Lock<crate::util::SendCell<State>>, fetch_id: RequestId, slot: kio::Producer<GroupFetch>) -> Self {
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
struct Accepted {
	/// The Track Alias the publisher bound to this subscription.
	alias: u64,

	/// The Track Properties it declared.
	properties: ietf::Properties,

	/// The largest Location in the track, absent when it has no content yet. That absence
	/// is what says a fill we asked for is owed nothing.
	largest: Option<ietf::Location>,
}

/// A subscriber whose publisher refuses every SUBSCRIBE with `refusal`, and the task set
/// it runs on.
#[cfg(test)]
pub(super) async fn refusing_upstream(
	version: Version,
	refusal: ietf::RequestError<'_>,
) -> (Subscriber, crate::util::TaskSet) {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	writer.varint(ietf::RequestError::ID).await.unwrap();
	writer.encode(&refusal).await.unwrap();
	let script = log.writes.lock().unwrap().clone();
	let (tasks, task_set) = crate::util::TaskSet::new();
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(crate::lite::test_transport::ScriptedSession::new(script)),
		crate::model::ProduceTest::produce(crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap())),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);
	(subscriber, task_set)
}

/// A publisher's answer to a SUBSCRIBE, or to the REQUEST_UPDATE resuming one.
enum Answer {
	Accepted(Accepted),
	/// A REQUEST_ERROR: the error its code reads as, and the Retry Interval it asked for.
	Refused(Error, Duration),
}

/// What a subscription is for: the origin's request, until the first SUBSCRIBE_OK
/// accepts it, then the copy it became, subscribed again after lingering.
enum Target {
	Request(track::Request),
	Resume(Idle),
}

impl Target {
	/// The subscribers' aggregate demand.
	fn subscription(&self) -> Option<track::Subscription> {
		match self {
			Self::Request(request) => request.subscription(),
			Self::Resume(idle) => idle.track.subscription(),
		}
	}

	/// The group a join asked for past the newest cached, which a new SUBSCRIBE carries as
	/// NEW_GROUP_REQUEST. A request has nothing cached for a join to be judged against.
	fn new_group(&self) -> Option<u64> {
		let Self::Resume(idle) = self else {
			return None;
		};
		let wanted = idle.demand.asked()?;
		let latest = idle.track.latest_key()?;
		(wanted > latest).then_some(wanted)
	}

	fn producer(&self) -> Option<&track::Producer> {
		match self {
			Self::Request(_) => None,
			Self::Resume(idle) => Some(&idle.track),
		}
	}

	/// The subscription could not be made: the track fails with `err`.
	fn fail(self, err: Error) {
		match self {
			Self::Request(request) => request.reject(err),
			Self::Resume(idle) => {
				let _ = idle.track.abort(err);
			}
		}
	}
}

/// The model's info for a track a `version` publisher described (SUBSCRIBE_OK or
/// TRACK_STATUS_OK).
///
/// The copy keeps the units the publisher declared, so it matches a copy of the same
/// identity that arrived over another route: resuming across routes refuses one whose
/// metadata differs. A sealed TIMESCALE travels downstream unchanged, so it must too.
fn accepted_info(properties: &ietf::Properties, version: Version) -> track::Info {
	let mut info = track::Info::default()
		.with_compression(match properties.compress {
			true => crate::track::Compression::Deflate,
			false => crate::track::Compression::None,
		})
		.with_timescale(properties.timescale)
		.with_max_age(properties.max_cache_duration)
		// A track without the property gets the default.
		.with_priority(super::priority::from_wire(
			properties.priority.unwrap_or(super::priority::DEFAULT_WIRE),
		))
		// A publisher answering NEW_GROUP_REQUEST refreshes on any join with a delta to skip;
		// this session carries the request back to it.
		.with_refresh(track::Refresh::default().with_ratio(properties.dynamic_groups.then_some(0)));
	info.properties = Some(std::sync::Arc::new(crate::model::object::TrackProperties {
		version,
		values: properties.unknown.clone(),
	}));
	info
}

/// Why a track a `version` publisher answered with `properties` is neither processed nor
/// forwarded, if it is not.
fn refused(properties: &ietf::Properties, version: Version, negotiated: bool) -> Option<ietf::properties::Refused> {
	if properties.compress && !negotiated {
		return Some(ietf::properties::Refused::Extension);
	}
	let info = accepted_info(properties, version);
	info.properties.as_deref()?.refused(&info)
}

/// The Largest Group a subscription knows: its SUBSCRIBE_OK's, or a newer one since.
fn largest_group(track: &track::Producer, answer: Option<ietf::Location>) -> Option<u64> {
	answer.map(|largest| largest.group).max(track.latest_key())
}

/// Whether `subscription` needs a live feed for a copy whose publisher reported its Largest
/// Object in group `edge`: a reader asked for it ([`track::Subscription::feed`]), or one of
/// its ranges is open, counts back from the live edge, or reaches the group the publisher
/// may still be writing. Ranges wholly below it read only history, which fills serve when
/// each names one key. A wider one subscribes instead: its fill would FETCH every key in it,
/// which a previous release answers only for one group.
fn wants_feed(subscription: &track::Subscription, edge: Option<u64>) -> bool {
	if subscription.ranges.is_empty() {
		return false;
	}
	let history = subscription.start().is_some() && subscription.end().zip(edge).is_some_and(|(end, edge)| end <= edge);
	// An empty range, ending before it starts, fetches nothing either.
	let one_key = subscription.ranges.iter().all(|range| {
		matches!(
			(range.start, range.end),
			(track::Start::Time(start), Some(end)) if end <= start
		)
	});
	subscription.feed || !history || !one_key
}

/// A copy with no subscription upstream, kept for fetches and a returning subscriber.
struct Idle {
	track: track::Producer,
	/// Serves its cache misses with a group FETCH, subscribed or not.
	dynamic: track::Requests,
	demand: track::Demand,
	/// The Track Properties the publisher declared for the copy. A resumed SUBSCRIBE that
	/// opts out of them is answered without them, so the copy keeps these.
	properties: ietf::Properties,
	/// The publisher ended the track, so a returning subscriber reads the copy as it is.
	finished: bool,
}

struct TrackState {
	datagram: Option<crate::datagram::Producer>,
	producer: Option<track::Producer>,
	/// The origin request, until SUBSCRIBE_OK accepts it. Abort rejects this: the
	/// producer does not exist yet, and dropping the setup task would be `Dropped`.
	pending: Option<track::Request>,
	name: String,
	alias: Option<u64>,

	// The backfill this subscription asked for, and the rendezvous between its fetch
	// stream and the subgroup stream carrying the rest of the group.
	fill: kio::Producer<Fill>,

	// The broadcast this track was subscribed from. With the track name, it forms the
	// full track name, which is what decides whether a repeated
	// alias is the fatal collision (one alias, two tracks) or the legal sharing of an alias
	// across subscriptions.
	broadcast: Path,

	// Units and Object ID timing mode for this track's objects, from SUBSCRIBE_OK's
	// Track Properties. Default (untimed) until it arrives.
	timing: Option<Timescale>,
	fill_largest: Option<u64>,
	// Where the exact sent update's fill starts, and its last group unless it runs to the
	// answer's Largest Object. A snapshot below its start opens no fill stream.
	fill_range: Option<(ietf::Location, Option<u64>)>,

	// The joining FETCH or latest fill update's own request id, when one was sent.
	fetch_id: Option<RequestId>,
	// The last group a replaced fill failed to head. Its mid-group tail can still arrive
	// after a later fill settles, with the same hole at the front. A watermark rather than
	// every failed group, so repeated updates cannot grow it: a mid-group stream at or
	// below it can only be one already in flight before the update, so dropping it costs
	// at most a late group.
	headless_through: Option<u64>,

	// The data streams read so far, which PUBLISH_DONE's Stream Count is checked against.
	tail: kio::Producer<Tail>,
}

impl TrackState {
	fn fill_ok(&mut self, largest: Option<ietf::Location>) {
		if let Ok(mut fill) = self.fill.write()
			&& matches!(*fill, Fill::Requested)
		{
			self.fill_largest = largest.map(|largest| largest.group);
			*fill = if largest.is_some_and(|largest| {
				self.fill_range
					.is_none_or(|(start, _)| (start.group, start.object) <= (largest.group, largest.object))
			}) {
				Fill::Serving(self.timing)
			} else {
				Fill::Done
			};
		}
	}

	/// The groups a widening's fill owes, empty for a join's, which only heads one group.
	fn fill_groups(&self) -> std::ops::Range<u64> {
		match (self.fill_range, self.fill_largest) {
			(Some((start, end)), Some(largest)) => {
				start.group..end.map_or(largest, |end| end.min(largest)).saturating_add(1)
			}
			_ => 0..0,
		}
	}

	#[cfg(test)]
	fn new(producer: track::Producer, broadcast: Path, fill: kio::Producer<Fill>) -> Self {
		let mut state = Self::pending(producer.name().to_owned(), broadcast, fill);
		state.producer = Some(producer);
		state
	}

	fn pending(name: String, broadcast: Path, fill: kio::Producer<Fill>) -> Self {
		Self {
			datagram: None,
			producer: None,
			pending: None,
			name,
			alias: None,
			broadcast,
			timing: None,
			fill_largest: None,
			fill_range: None,
			fill,
			fetch_id: None,
			headless_through: None,
			tail: Default::default(),
		}
	}
}

struct BroadcastState {
	// The route announced into our origin for this namespace, post-charge: the newest
	// live advertisement's.
	route: crate::origin::RouteInfo,

	// Each live advertisement of the namespace with the route it describes, oldest first.
	// A publisher replacing its identity withdraws one advertisement and makes another, on
	// separate streams that can arrive in either order: the newest stands until it goes,
	// and an update to an older one changes nothing. Session draining lives on the active route.
	adverts: Vec<(u64, crate::origin::RouteInfo)>,

	// The served route: dropping it (and the serve task's clone) retracts the
	// route and rejects its queued requests. `None` while the session's limit holds
	// it back, though the peer still advertises it. With it, the slots it takes past `_slot`:
	// one for each place past the first it is filed at.
	dynamic: Option<(crate::origin::Claim, crate::session::Slot)>,

	// Bumped each time the route attaches, so a serve task outlived by a limit that
	// took the route away and gave it back ends rather than serve beside the new one.
	generation: u64,

	// How many of them their own request token authorized. While any is live the
	// namespace is exempt from the session's limit.
	tokens: usize,

	// Closes as the namespace is retracted, which closes every source minted under it.
	live: kio::Producer<()>,

	// Counts this namespace against the session's announce cap until it is retracted.
	_slot: crate::auth::Hold,
}

/// A namespace request and the authorization selected at dispatch.
struct IncomingNamespace {
	msg: ietf::PublishNamespace,
	peer: cluster::Peer,
	gate: crate::auth::Gate,
}

/// What authorized one advertisement.
enum Admit {
	/// The session, so the limit holds it back while it does not cover the namespace.
	/// Carries the announce slot its stream already took, when it took one.
	Session(Option<crate::auth::Hold>),
	/// Its own request token, which stands in for the limit. Carries the announce slot
	/// taken before verification, when the namespace was not attached yet.
	Token(Option<crate::auth::Hold>),
}

/// What admitted a PUBLISH_NAMESPACE: its own token's grant, if one did, and the announce
/// slot it took, which a re-attach reuses.
struct Admission {
	grant: Option<crate::auth::RequestGrant>,
	slot: Option<crate::auth::Hold>,
}

impl Admission {
	/// How [`Subscriber::start_announce`] attaches it.
	fn admit(&self) -> Admit {
		match self.grant {
			Some(_) => Admit::Token(self.slot.clone()),
			None => Admit::Session(self.slot.clone()),
		}
	}
}

/// How a live advertisement ends, written once its route is released.
#[derive(Debug)]
enum Withdraw {
	/// Nothing more to write: the peer withdrew it, or the stream ended.
	Done,
	/// Close our side and wait for the peer to read everything.
	Close,
	/// Refuse the request, then close.
	Reject(crate::auth::Refusal),
	/// Refuse an update, then cancel the advertisement.
	Cancel(crate::auth::Refusal),
}

/// What one advertisement said, once its parameters are resolved against the session.
struct Advertised {
	/// The route it describes, with this link's price already charged. The prefix
	/// is stamped where the advertisement attaches (the namespace).
	route: crate::origin::RouteInfo,
}

/// One NAMESPACE a SUBSCRIBE_NAMESPACE stream holds, live on the wire until its
/// NAMESPACE_DONE whether or not its route is attached.
struct Advertisement {
	/// Names its attached route to [`Subscriber::stop_announce`] and
	/// [`Subscriber::update_announce`]; `None` while it loops back through us or falls
	/// outside the scope.
	id: Option<u64>,
	/// Counts it against the session's announce cap until its NAMESPACE_DONE, attached or
	/// not; the namespace's route shares it rather than taking a second.
	slot: crate::auth::Hold,
}

/// What a PUBLISH_NAMESPACE stream advertises, kept current across its updates.
struct Held {
	/// The MoQ Cluster parameters, which a REQUEST_UPDATE carries only when they change.
	cluster: Option<cluster::Advert>,
}

/// A joining request may be abandoned before it takes an ID. Once committed, the session
/// owns ending it on the wire.
struct JoiningTask {
	work: Option<JoinFetch>,
	state: kio::Shared<JoiningState>,
	tasks: Tasks,
}

#[derive(Default)]
struct JoiningState {
	committed: bool,
	cancelled: bool,
}

impl JoiningTask {
	/// Ready once the join is done with: `Err` when the head it owes is never coming.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Some(work) = self.work.as_mut() else {
			return Poll::Ready(Ok(()));
		};
		let res = ready!(work.poll(waiter));
		self.work = None;
		Poll::Ready(res)
	}
}

impl Drop for JoiningTask {
	fn drop(&mut self) {
		let committed = {
			let mut state = self.state.lock();
			state.cancelled = true;
			state.committed
		};
		if committed && let Some(mut work) = self.work.take() {
			// The session owns cancelling the request, including after the subscription
			// ends: closing it once its header is out, or resetting it while the peer's
			// send window still holds the header back.
			self.tasks
				.push(move |waiter: &kio::Waiter| work.poll(waiter).map(|_| ()));
		}
	}
}

#[derive(Clone)]
pub(super) struct Subscriber {
	// Scoped to a minted source on the clone that serves its requests.
	validity: crate::model::broadcast::RequestValidity,
	// Arms the track-alias and request-id timeouts.
	runtime: crate::clock::Deadlines,
	session: Transport,
	// Traffic stats are attributed through this tagged origin handle.
	origin: origin::Producer,
	control: Control,
	// The id the session assigned the peer: a fresh one per dialed or accepted session,
	// unless the caller pinned one with `with_peer_node`. Every route this session lands is attributed to it
	// (`RouteInfo::peer_node`), whatever the peer declares. It also names this link
	// for split-horizon (`Route.via`) when the peer declares none of its own (see
	// `session_route`): base moq-transport carries no hop ids, so a peer only has an
	// identity if it negotiated the MoQ Cluster extension.
	//
	// The assigned id stays local: it is never written into a hop chain, so a peer
	// that withheld an identity is not named on the wire.
	peer_node: crate::NodeId,
	// Our own Hop ID, which an advertisement must not already contain: one that does
	// looped back through us.
	self_origin: crate::Hop,
	// What the peer declared in its SETUP.
	peer_setup: peer::PeerSetup,
	// Local policy for what pulling from this peer costs, overriding whatever it
	// declared. See `cluster::link_cost`.
	cost: Option<u64>,
	// Check the recursive subscription graph once, before it nests inside driver tasks.
	state: Lock<crate::util::SendCell<State>>,
	tasks: Tasks,
	version: Version,
	// Set once either side sends a GOAWAY, or while the peer is stale; this session's routes then
	// rank below every available route (draining), so a replacement session outranks it.
	// Requests keep opening, deliberately past draft-22 section 9.2's SHOULD NOT: refusing
	// them would fail requests that land before the replacement is up.
	draining: crate::goaway::Draining,
	// Our grant: a subscription it stops covering is cancelled.
	auth: crate::auth::Link,
	// Namespaces the peer may have announced at once (`session::Limits::announces`).
	pub(super) announces: crate::session::Slots,
	// Tracks SUBSCRIBE_TRACKS lists to us at once (`session::Limits::tracks`).
	pub(super) tracks: crate::session::Slots,
	// What SUBSCRIBE_TRACKS lists of the peer's tracks.
	listings: Lock<tracks::Listings>,
}

/// One SUBSCRIBE_NAMESPACE on its stream.
struct NamespaceRequest {
	stream: Stream<Transport, Version>,
	messages: super::request_stream::Messages,
	prefix: Path,
	/// Set once the request goes out.
	request_id: Option<RequestId>,
	/// The revision of the session credential it last carried, if it carried one.
	credential: Option<u64>,
	/// Whether a REQUEST_UPDATE renewing it awaits its answer.
	renewing: bool,
	/// The suffixes this stream advertised, with the advertisement each one holds, so a
	/// repeat is recognized as an update to it rather than a second one (which would
	/// leak the refcount).
	live: HashMap<Path, Advertisement>,
}

/// Resolve the subscription a data stream belongs to.
///
/// SUBSCRIBE_OK can be reordered behind the stream it describes, so an alias we have not
/// seen is worth waiting on briefly (draft-22 section 9.9). Three outcomes:
/// the subscription, `Error::Stream(StreamError::Cancel)` for an alias we retired, and `Error::Stream(StreamError::NotFound)`
/// once the wait expires without any binding at all.
struct ResolveAlias {
	aliases: kio::Consumer<AliasTable>,
	alias: u64,
	timeout: crate::clock::Deadline,
}

impl ResolveAlias {
	fn new(runtime: &crate::clock::Deadlines, aliases: kio::Consumer<AliasTable>, alias: u64) -> Self {
		Self {
			aliases,
			alias,
			timeout: crate::clock::Deadline::after(runtime, TRACK_ALIAS_TIMEOUT),
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<RequestId, Error>> {
		let alias = self.alias;
		let resolved = self.aliases.poll(waiter, |aliases| match aliases.map.get(&alias) {
			Some(Alias::Active(request_id)) => Poll::Ready(Ok(*request_id)),
			// A subscription we already cancelled, whose publisher has not caught up with
			// our STOP_SENDING. Discard the group now rather than waiting out the timeout
			// for a binding that is never coming.
			Some(Alias::Retired) => Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			// Nothing reads a paused subscription, so its groups are refused.
			Some(Alias::Paused(_)) => Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			Some(Alias::Resuming(_)) | None if aliases.ended => {
				Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
			}
			Some(Alias::Resuming(_)) | None => Poll::Pending,
		});
		if let Poll::Ready(result) = resolved {
			return Poll::Ready(result.unwrap_or(Err(Error::Stream(crate::StreamError::Cancel))));
		}
		if self.timeout.poll(waiter).is_ready() {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
		}
		Poll::Pending
	}
}

/// Await [`ResolveAlias`].
#[cfg(test)]
async fn resolve_track_alias(
	runtime: &crate::clock::Deadlines,
	aliases: kio::Consumer<AliasTable>,
	alias: u64,
) -> Result<RequestId, Error> {
	let mut resolve = ResolveAlias::new(runtime, aliases, alias);
	kio::wait(|waiter| resolve.poll(waiter)).await
}

impl Subscriber {
	#[expect(
		clippy::too_many_arguments,
		reason = "private plumbing; a single-use argument struct would only rename the parameters"
	)]
	pub fn new(
		runtime: crate::clock::Deadlines,
		session: Transport,
		origin: origin::Producer,
		control: Control,
		peer_node: crate::NodeId,
		peer_setup: peer::PeerSetup,
		self_origin: crate::Hop,
		cost: Option<u64>,
		version: Version,
		tasks: Tasks,
		going_away: crate::goaway::GoingAway,
	) -> Self {
		let draining = crate::goaway::Draining::new(going_away, session.liveness());
		Self {
			runtime,
			session,
			origin,
			control,
			peer_node,
			self_origin,
			peer_setup,
			cost,
			state: Default::default(),
			tasks,
			version,
			draining,
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			tracks: Default::default(),
			listings: Default::default(),
			validity: Default::default(),
		}
	}

	/// Bound what we subscribe to by the grant this session's tokens earn,
	/// and what the peer may publish to us by the session's limit, as either changes.
	///
	/// Set the session's slots first: the task following the limit serves with a copy of them.
	pub fn with_auth(mut self, auth: crate::auth::Link) -> Self {
		self.auth = auth;
		let this = self.clone();
		let mut epoch = 0;
		self.tasks
			.push(move |waiter: &kio::Waiter| this.poll_limit(&mut epoch, waiter));
		self
	}

	/// Follow the session's limit, holding back every namespace a new limit no longer
	/// covers, then attaching every withheld one it does.
	fn poll_limit(&self, epoch: &mut u64, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			// Read under the lock, so nothing applies a newer limit before this one is done.
			let mut state = self.state.lock();
			let permit = ready!(self.auth.poll_permit(crate::auth::Direction::Subscribe, epoch, waiter));
			self.withhold(&mut state, &permit);
			state.limit_epoch = *epoch;
			let mut attached = Vec::new();
			for (path, entry) in state.broadcasts.iter_mut() {
				if permit.within_limit(path.as_str())
					&& let Ok(Some(generation)) = self.reattach(path, entry)
				{
					attached.push((path.clone(), generation));
				}
			}
			drop(state);
			for (path, generation) in attached {
				self.serve_route(path, generation);
			}
		}
	}

	/// Hold back every namespace the session's limit no longer covers, once per limit.
	///
	/// Runs before anything takes a slot, so a limit that moves places between namespaces fits
	/// the cap whichever task sees it first. Costs nothing until the limit changes.
	fn release_excluded(&self, state: &mut State) {
		while let Poll::Ready(permit) = (self.auth).poll_permit(
			crate::auth::Direction::Subscribe,
			&mut state.limit_epoch,
			&kio::Waiter::noop(),
		) {
			self.withhold(state, &permit);
		}
	}

	/// Hold back every namespace `permit` does not cover, giving back the slots it took past
	/// its first. Tracks in flight end on their own gates, with `Unauthorized`.
	fn withhold(&self, state: &mut State, permit: &crate::auth::Permit) {
		for (path, entry) in state.broadcasts.iter_mut() {
			// A namespace its own request token authorized is exempt from the limit.
			if entry.tokens == 0 && entry.dynamic.is_some() && !permit.within_limit(path.as_str()) {
				tracing::info!(route = %crate::path::Rooted(self.origin.root(), path), "namespace no longer authorized");
				entry.dynamic = None;
				// Dropping the namespace's token closes every source minted under it.
				entry.live = Default::default();
			}
		}
	}

	/// Serve the requests beneath one attached namespace on its own task.
	fn serve_route(&self, path: Path, generation: u64) {
		// stop_announce is the authoritative remover: it drops the entry (retracting the
		// route) once the announce refcount hits zero, which is what ends the route, as does
		// a limit holding it back.
		self.tasks.push(RunRoute::new(self.clone(), path, generation));
	}

	/// End every active subscription with the error that ended the session.
	pub fn abort(&self, err: &Error) {
		self.state.lock().abort(err);
	}

	/// Settle waits for control state that cannot arrive on the closed transport,
	/// retaining known aliases and tracks until their buffered data is consumed.
	pub fn settle_control(&self) {
		let state = self.state.lock();
		if let Ok(mut aliases) = state.aliases.write() {
			aliases.ended = true;
		}
		for track in state.subscribes.values() {
			if let Ok(mut fill) = track.fill.write()
				&& matches!(*fill, Fill::Requested | Fill::Serving(_))
			{
				*fill = Fill::Done;
			}
		}
		for fetch in state.group_fetches.values() {
			if let Ok(mut fetch) = fetch.write()
				&& matches!(*fetch, GroupFetch::Pending)
			{
				*fetch = GroupFetch::Done;
			}
		}
	}

	/// Leave `alias` in the state a cancelled subscription leaves behind: bound to a
	/// subscription, then retired.
	///
	/// The alias table is private to this module and the loop that answers a group for a
	/// retired alias lives in `session.rs`, so this is what lets that loop be driven end to
	/// end from there.
	#[cfg(test)]
	pub(super) fn retire_alias(&self, alias: u64) {
		// Which request owned the alias does not matter, only that retirement follows the
		// same binding it does in production.
		const REQUEST_ID: RequestId = RequestId(0);

		let aliases = self.state.lock().aliases.clone();
		insert_track_alias(&aliases, alias, REQUEST_ID).expect("bind the alias");
		retire_track_alias(&aliases, alias, REQUEST_ID, &Path::default(), "track");
	}

	/// What the peer declared in its SETUP. See [`super::Publisher::peer`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub(super) fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<cluster::Peer> {
		self.peer_setup.poll_get(waiter).map(|peer| peer.cluster)
	}

	/// The announcing session's declared or assigned identity, for split-horizon.
	///
	/// Local selection state: it is stored as `Route.via` and never written into the
	/// hop chain, so an assigned id is not forwarded as a name for a peer that
	/// declined to give one.
	fn via(&self, peer: &cluster::Peer) -> crate::Hop {
		peer.identity().unwrap_or(self.peer_node.into())
	}

	/// The route for an advertisement that carries no path of its own.
	///
	/// Base moq-transport has no hops on the wire, so the chain is a single 0: the
	/// anonymous mark, forwarded unchanged. The session's assigned identity stays
	/// on `via` for split-horizon; putting it in the chain would publish a name for
	/// a peer that declined to give one.
	///
	/// The link is charged all the same. Such an advertisement carries no ROUTE_COST,
	/// which reads as 0, but the draft charges every advertisement for the direction it
	/// arrived over regardless. Skipping it would forward a paid upstream to
	/// cluster-aware peers as free and pull subscriptions onto the wrong relay.
	///
	/// It is charged only one hop, though the chain it stands for may be arbitrarily
	/// long: a peer that carries no hop ids hides its depth, so this route understates
	/// its true length. An anonymous route already ranks below every identified one,
	/// so that understatement cannot beat a real path. Price such a link with
	/// [`crate::Client::with_cost`] among other anonymous routes.
	fn session_route(&self, peer: &cluster::Peer) -> crate::origin::RouteInfo {
		let mut hops = crate::Hops::new();
		hops.push(crate::Hop::UNKNOWN)
			.expect("an empty hop chain has room for one entry");
		crate::origin::RouteInfo::new()
			.with_hops(hops)
			.with_via(self.via(peer))
			.with_peer_node(self.peer_node)
			// A peer without Cluster contributes only the arriving link price.
			.with_cost(crate::origin::Cost::UNKNOWN.charged(cluster::link_cost(self.cost, peer)))
	}

	/// The route an advertisement describes, or `None` when it must be discarded.
	///
	/// A negotiated peer supplies the path and cost, so the route is what the mesh
	/// actually knows: the full chain, and the accumulated cost plus this link's price.
	/// A received 0 stays 0. An advertisement whose path already contains our own Hop
	/// ID looped back, and neither forwarding it nor subscribing through it is safe.
	fn route(&self, advert: Option<&cluster::Advert>, peer: &cluster::Peer) -> Option<Advertised> {
		let Some(advert) = advert else {
			return Some(Advertised {
				route: self.session_route(peer),
			});
		};

		if advert.loops(self.self_origin) || advert.hops.hops().len() > self.origin.max_hops().get() {
			return None;
		}

		Some(Advertised {
			route: advert
				.route(cluster::link_cost(self.cost, peer))
				.with_via(self.via(peer))
				.with_peer_node(self.peer_node),
		})
	}

	/// Bind the alias the publisher chose for this subscription.
	///
	/// Two failures, and only one of them is the session's. A publisher may hand the same
	/// alias to several subscriptions of one track, which draft-22 section 3.1.3 allows and
	/// expects the subscriber to demux by re-applying each subscription's filter. Ours are
	/// all LargestObject, so they are indistinguishable and we cannot: that costs the one
	/// subscription ([`StreamError::NotSupported`]). The same alias naming a *different* track is
	/// the collision section 11.1 makes fatal ([`Error::Duplicate`]).
	fn register_alias(&self, request_id: RequestId, alias: u64) -> Result<(), Error> {
		let mut state = self.state.lock();
		if !state.subscribes.contains_key(&request_id) {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}

		if let Err(err) = insert_track_alias(&state.aliases, alias, request_id) {
			return Err(match self.alias_names_same_track(&state, alias, request_id) {
				true => Error::Stream(crate::StreamError::NotSupported),
				false => err,
			});
		}

		state.subscribes.get_mut(&request_id).unwrap().alias = Some(alias);
		Ok(())
	}

	/// Move the alias the subscription with `request_id` is bound to into `to`.
	fn rebind_alias(&self, request_id: RequestId, to: Alias) {
		let state = self.state.lock();
		if let Some(alias) = state.subscribes.get(&request_id).and_then(|track| track.alias) {
			rebind_track_alias(&state.aliases, alias, request_id, to);
		}
	}

	/// Whether the subscription already holding `alias` is for the same full track name as
	/// `request_id`, making the repeat legal sharing rather than a collision.
	fn alias_names_same_track(&self, state: &State, alias: u64, request_id: RequestId) -> bool {
		let aliases = state.aliases.read();
		let Some(holder) = aliases.map.get(&alias).and_then(|held| held.holder()) else {
			return false;
		};

		let (Some(held), Some(new)) = (state.subscribes.get(&holder), state.subscribes.get(&request_id)) else {
			return false;
		};
		held.broadcast == new.broadcast && held.name == new.name
	}

	/// Take the origin request back out of a subscription that is still setting up.
	fn take_pending(&self, request_id: RequestId) -> Option<track::Request> {
		self.state.lock().subscribes.get_mut(&request_id)?.pending.take()
	}

	/// The session credential a new request carries, and the revision it then holds for
	/// [`Self::poll_renewal`]: `None` for one that goes out without a token.
	fn credential(&self) -> (Option<RequestToken>, Option<u64>) {
		let mut seen = 0;
		let token = self.auth.carried(&mut seen);
		let held = token.is_some().then_some(seen);
		(token.map(RequestToken), held)
	}

	/// The session credential a request holding revision `held` renews with, once it changed:
	/// a previous-release acceptor renews only the request a token arrives on. A request that
	/// went out without one is never sent one, which such an acceptor refuses.
	fn poll_renewal(&self, held: &mut Option<u64>, waiter: &kio::Waiter) -> Option<RequestToken> {
		let seen = held.as_mut()?;
		match self.auth.poll_carried(seen, waiter) {
			Poll::Ready(token) => token.map(RequestToken),
			Poll::Pending => None,
		}
	}

	fn remove_subscribe(&self, request_id: RequestId) -> Option<TrackState> {
		let mut state = self.state.lock();
		let track = state.subscribes.remove(&request_id)?;
		if let Some(fetch_id) = track.fetch_id {
			state.fetches.remove(&fetch_id);
		}
		if let Some(alias) = track.alias {
			retire_track_alias(&state.aliases, alias, request_id, &track.broadcast, &track.name);
		}
		// The subscription is over, so the tail a fill's head was waiting for is never
		// coming. A publisher's clean end already published the head, so what is left was
		// cut short by us or a failure: cancel it rather than drop the producer unfinished.
		if let Ok(mut fill) = track.fill.write() {
			fill.stop();
		}
		Some(track)
	}

	pub(super) fn stats(&self) -> &crate::stats::Session {
		self.origin.stats()
	}

	/// Send SUBSCRIBE_NAMESPACE for one prefix on a bidi stream, and read what it reports
	/// until the peer ends it or `live` closes: [`NamespaceSubscription`] awaited.
	#[cfg(test)]
	async fn run_subscribe_namespace(
		&mut self,
		stream: Stream<Transport, Version>,
		prefix: Path,
		snapshot: crate::model::Snapshot,
		live: kio::Consumer<()>,
	) -> Result<namespaces::Ended, Error> {
		let mut request = NamespaceSubscription::new(self.clone(), stream, prefix, snapshot, live);
		kio::wait(|waiter| request.poll(waiter)).await
	}

	/// Send the request and read its answers until either side ends it.
	fn poll_subscribe_namespace(
		&mut self,
		request: &mut NamespaceRequest,
		phase: &mut NamespacePhase,
		snapshot: &mut Option<crate::model::Snapshot>,
		live: &kio::Consumer<()>,
		waiter: &kio::Waiter,
	) -> Poll<Result<namespaces::Ended, Error>> {
		loop {
			match phase {
				NamespacePhase::Setup => {
					// Hidden namespaces are requested too, as on moq-lite: the session mirrors the
					// peer into the origin and each local reader opts in on its own. The parameter
					// fails decoding at a peer that doesn't know it, so it waits on the peer's SETUP
					// to say whether it does (MoQ Hidden).
					let declared = ready!(self.peer_setup.poll_get(waiter));
					let hidden = declared.hidden;
					let prefix = request.prefix.clone();

					let request_id = self.control.next_request_id();
					request.request_id = Some(request_id);
					let (token, credential) = self.credential();
					request.credential = credential;
					request.messages.carrying(&self.auth, credential);

					let msg = ietf::SubscribeNamespace {
						authorization_token: token,
						request_id,
						namespace: prefix.clone(),
						hidden,
					};
					// Flushed while waiting for the answer, so `live` closing still ends a request the
					// peer's send window holds back.
					request
						.stream
						.writer
						.buffer_message(ietf::SubscribeNamespace::ID, &msg)?;

					tracing::debug!(%prefix, "subscribe_namespace started");
					*phase = NamespacePhase::Answer { declared };
				}
				NamespacePhase::Answer { declared } => {
					let declared = *declared;
					// Read response
					let Some(framed) = ready!(Self::poll_namespace_message(request, live, waiter))? else {
						return Poll::Ready(Ok(namespaces::Ended::Local));
					};
					let super::request_stream::Framed(type_id, body) =
						framed.ok_or_else(|| request.messages.failed(Error::ProtocolViolation))?;
					let mut data = body.decoder(self.version);

					let count = match type_id {
						ietf::RequestOk::ID => ietf::RequestOk::decode_msg(&mut data, self.version)?.active,
						ietf::RequestError::ID => {
							let msg = ietf::RequestError::decode_msg(&mut data, self.version)?;
							request.messages.refused(msg.error_code);
							let err =
								request::from_code(msg.error_code, request::Kind::SubscribeNamespace, self.version);
							tracing::warn!(%err, reason = %msg.reason_phrase, "subscribe_namespace error");
							return Poll::Ready(Err(err));
						}
						_ => return Poll::Ready(Err(Error::UnexpectedMessage)),
					};

					tracing::debug!(prefix = %request.prefix, ?count, "subscribe_namespace ok");

					// MoQ Active Count says how many NAMESPACE messages make up the initial set.
					// Without it, the answer is the best boundary there is.
					if count.is_none()
						&& let Some(snapshot) = snapshot.take()
					{
						snapshot.land_unmarked();
					}
					let initial = count.unwrap_or(0);
					if initial == 0 {
						*snapshot = None;
					}

					// The extensions change the NAMESPACE encoding, so we can't parse one until
					// the peer's SETUP says whether it negotiated them, which it has by now.
					let peer = declared.cluster;
					*phase = NamespacePhase::Entries(Entries {
						negotiated: ietf::Negotiated {
							cluster: peer.negotiated(),
						},
						peer,
						initial,
						// Each entry routes into the origin, so a peer streaming them must not hold
						// the session's other tasks.
						budget: kio::coop::Budget::new(32),
					});
				}
				NamespacePhase::Entries(entries) => {
					return self.poll_namespace_entries(request, entries, snapshot, live, waiter);
				}
			}
		}
	}

	/// The next message on a SUBSCRIBE_NAMESPACE stream: `None` once `live` closes,
	/// `Some(None)` once the peer finishes the stream.
	fn poll_namespace_message(
		request: &mut NamespaceRequest,
		live: &kio::Consumer<()>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<Option<super::request_stream::Framed>>, Error>> {
		let NamespaceRequest { stream, messages, .. } = request;
		if live.poll_closed(waiter).is_ready() {
			return Poll::Ready(Ok(None));
		}
		ready!(stream.writer.poll_flush(waiter))?;
		messages
			.poll_next(&mut stream.reader, waiter)
			.map(|next| next.map(Some))
	}

	/// End a request the session ended, returning the wait for it to leave the wire, so an
	/// overlapping one can go out: a peer may refuse a prefix that overlaps one it still
	/// holds. `None` when there is nothing to wait on.
	///
	/// The stream closes (a FIN on draft-18, a reset on draft-22) and is read until the peer
	/// closes its half.
	fn unsubscribe_namespace(&self, request: NamespaceRequest) -> Option<Unsubscribe> {
		let NamespaceRequest {
			stream: Stream { mut writer, mut reader },
			messages,
			prefix,
			request_id,
			renewing,
			..
		} = request;
		// Nothing went out, so there is nothing to end.
		request_id?;
		// The request never reached the peer whole, so it holds nothing to wait on. A renewal
		// goes out only once the peer answered, so one still buffered leaves the request live there.
		if !writer.is_flushed() && !renewing {
			tracing::debug!(%prefix, "subscribe_namespace abandoned before it was sent");
			reader.abort(&Error::Stream(crate::StreamError::Cancel));
			writer.abort(&Error::Stream(crate::StreamError::Cancel));
			return None;
		}
		tracing::debug!(%prefix, "unsubscribe_namespace");

		// A FIN behind a renewal still buffered would cut it short, so that resets instead.
		let writer = match super::request_stream::fin_cancels(self.version) && writer.is_flushed() {
			true => {
				let _ = writer.finish();
				Some(writer)
			}
			false => {
				writer.abort(&Error::Stream(crate::StreamError::Cancel));
				None
			}
		};
		Some(Unsubscribe {
			session: self.session.clone(),
			_writer: writer,
			reader,
			messages,
			// A peer still streaming entries must not hold the session's other tasks.
			budget: kio::coop::Budget::new(32),
		})
	}

	/// Read NAMESPACE / NAMESPACE_DONE entries until either side ends the request.
	///
	/// `request.live` tracks the suffixes this stream has advertised, so a repeat is
	/// recognized as an update rather than a second advertisement, and the caller can
	/// release whatever is still held when the stream ends.
	fn poll_namespace_entries(
		&mut self,
		request: &mut NamespaceRequest,
		entries: &mut Entries,
		snapshot: &mut Option<crate::model::Snapshot>,
		live: &kio::Consumer<()>,
		waiter: &kio::Waiter,
	) -> Poll<Result<namespaces::Ended, Error>> {
		let Entries {
			peer,
			negotiated,
			initial,
			budget,
		} = entries;
		loop {
			ready!(budget.poll_yield(waiter));
			// Every counted NAMESPACE is in the origin by now, dropped ones included.
			if *initial == 0 {
				*snapshot = None;
			}
			// Renew the credential it holds, one update at a time.
			if !request.renewing
				&& let Some(token) = self.poll_renewal(&mut request.credential, waiter)
			{
				let update = ietf::SubscribeUpdate {
					request_id: self.control.next_request_id(),
					subscriber_priority: None,
					forward: None,
					filter: None,
					authorization_token: Some(token),
					new_group: None,
					fill: None,
				};
				request
					.stream
					.writer
					.buffer_message(ietf::SubscribeUpdate::ID, &update)?;
				request.messages.carrying(&self.auth, request.credential);
				request.renewing = true;
			}
			let super::request_stream::Framed(type_id, body) =
				match ready!(Self::poll_namespace_message(request, live, waiter))? {
					Some(Some(message)) => message,
					None => return Poll::Ready(Ok(namespaces::Ended::Local)),
					Some(None) => return Poll::Ready(Ok(namespaces::Ended::Peer)),
				};
			let prefix = &request.prefix;
			let live = &mut request.live;
			let mut data = body.decoder(self.version);

			match type_id {
				// The suffix is relative to the prefix we subscribed, which is itself
				// relative to our root -- so the join is too, which is what everything
				// below wants (`create_broadcast` joins the root itself).
				ietf::Namespace::ID => {
					let msg = ietf::Namespace::decode_body(&mut data, self.version, *negotiated)?;
					if !data.is_empty() {
						return Poll::Ready(Err(Error::WrongSize));
					}
					*initial = initial.saturating_sub(1);
					let path = prefix.join(&msg.suffix)?;
					let params = msg.params.unwrap_or_default();
					let held = match live.entry(path.clone()) {
						Entry::Occupied(entry) => entry.into_mut(),
						// The peer holds the namespace until its NAMESPACE_DONE whatever we make
						// of it, so it takes its announce slot before the decision.
						Entry::Vacant(entry) => entry.insert(Advertisement {
							id: None,
							slot: std::sync::Arc::new(self.acquire_announce(&mut self.state.lock())?),
						}),
					};
					let Some(advert) = self.route(params.cluster.as_ref(), peer) else {
						// Looped back through us: forwarding it would extend the loop and
						// subscribing through it would route us back to ourselves.
						//
						// An update replaces the advertisement it repeats, so a reflected
						// replacement retracts the route we were holding. Keeping it would
						// leave subscriptions on a path the peer no longer offers.
						//
						// The advertisement itself stays live on the wire.
						tracing::debug!(%path, "dropping reflected namespace");
						if let Some(id) = held.id.take() {
							let _ = self.stop_announce(path, id, false, false);
						}
						continue;
					};

					tracing::debug!(%path, hops = advert.route.hops.len(), cost = ?advert.route.cost, "namespace");
					match held.id {
						// A repeat replaces the advertisement atomically; nothing is torn
						// down merely because an update arrived.
						Some(id) => self.update_announce(path, id, advert)?,
						None => {
							match self.start_announce(path.clone(), advert, Admit::Session(Some(held.slot.clone()))) {
								Ok(id) => held.id = Some(id),
								// The interest names a pattern's literal head, so the peer
								// legitimately advertises namespaces beneath it that the
								// scope excludes; those are filtered here, not fatal.
								Err(Error::Stream(crate::StreamError::Unauthorized)) => {
									tracing::debug!(%path, "namespace outside the subscribe scope; ignoring");
								}
								// A name no broadcast may have, or one too deep beneath the session's
								// root, costs the peer only that namespace.
								Err(err @ (Error::Path(_) | Error::BoundsExceeded(_))) => {
									tracing::debug!(path = ?path.as_str(), %err, "namespace refused; ignoring");
								}
								Err(err) => return Poll::Ready(Err(err)),
							}
						}
					}
				}
				ietf::NamespaceDone::ID => {
					let msg = ietf::NamespaceDone::decode_msg(&mut data, self.version)?;
					let path = prefix.join(&msg.suffix)?;
					tracing::debug!(%path, "namespace_done");
					if let Some(id) = live.remove(&path).and_then(|held| held.id) {
						let _ = self.stop_announce(path, id, false, true);
					}
				}
				// The answer to a renewal. A refused one leaves the request to the peer, which
				// ends it if the credential it holds lapses.
				ietf::RequestOk::ID | ietf::RequestError::ID if request.renewing => {
					request.renewing = false;
					if type_id == ietf::RequestError::ID {
						let msg = ietf::RequestError::decode_msg(&mut data, self.version)?;
						request.messages.refused(msg.error_code);
						tracing::debug!(%prefix, reason = %msg.reason_phrase, "subscribe_namespace renewal refused");
					} else {
						ietf::RequestOk::decode_msg(&mut data, self.version)?;
					}
				}
				_ => {
					tracing::warn!(type_id, "unexpected message on subscribe_namespace stream");
					return Poll::Ready(Err(Error::UnexpectedMessage));
				}
			}
		}
	}
}

/// One SUBSCRIBE_NAMESPACE for one prefix on a bidi stream, read until the peer ends it or
/// `live` closes. The caller opens the stream, one per prefix.
///
/// A failure here is per-prefix, so the caller decides what it means for the
/// session: [`is_protocol_violation`] separates the peer's fault (fatal) from a
/// stream of ours that simply died (survivable).
///
/// `snapshot` holds the origin's announce consumers under the prefix short of
/// synced. It drops once the NAMESPACE messages MoQ Active Count promised are
/// in, on REQUEST_OK without the extension, or when no request goes out at all.
///
/// [`Ended::Local`](namespaces::Ended::Local) means `live` closed, and the request is
/// off the wire by the time it is ready.
struct NamespaceSubscription {
	this: Subscriber,
	live: kio::Consumer<()>,
	state: NamespaceSubscriptionState,
}

enum NamespaceSubscriptionState {
	/// Sending the request and reading what it reports.
	Running {
		request: NamespaceRequest,
		phase: NamespacePhase,
		snapshot: Option<crate::model::Snapshot>,
	},
	/// The session ended it: waiting for it to leave the wire.
	Leaving(Unsubscribe),
	Done,
}

/// How far a [`NamespaceSubscription`] has come.
enum NamespacePhase {
	/// Waiting on the peer's SETUP, which says how to encode the request.
	Setup,
	/// The request is buffered, waiting on its answer.
	Answer { declared: peer::Peer },
	/// Reading NAMESPACE and NAMESPACE_DONE.
	Entries(Entries),
}

/// What reading a SUBSCRIBE_NAMESPACE's entries needs.
struct Entries {
	peer: cluster::Peer,
	negotiated: ietf::Negotiated,
	/// NAMESPACE messages still owed before the first change, under MoQ Active Count.
	initial: u64,
	budget: kio::coop::Budget,
}

impl NamespaceSubscription {
	fn new(
		this: Subscriber,
		stream: Stream<Transport, Version>,
		prefix: Path,
		snapshot: crate::model::Snapshot,
		live: kio::Consumer<()>,
	) -> Self {
		let request = NamespaceRequest {
			stream: stream.with_stats(this.origin.stats()),
			messages: super::request_stream::Messages::new(this.session.clone()),
			prefix,
			request_id: None,
			credential: None,
			renewing: false,
			live: HashMap::new(),
		};
		Self {
			this,
			live,
			state: NamespaceSubscriptionState::Running {
				request,
				phase: NamespacePhase::Setup,
				snapshot: Some(snapshot),
			},
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<namespaces::Ended, Error>> {
		loop {
			match &mut self.state {
				NamespaceSubscriptionState::Running {
					request,
					phase,
					snapshot,
				} => {
					let res = ready!(
						self.this
							.poll_subscribe_namespace(request, phase, snapshot, &self.live, waiter)
					);
					match (&res, snapshot.take()) {
						// This side ended it, so nothing waits on its answer.
						(Ok(namespaces::Ended::Local), snapshot) => drop(snapshot),
						(_, Some(snapshot)) => snapshot.land_unmarked(),
						(_, None) => {}
					}

					// The stream owns every advertisement it carried, so release them however it
					// ends: a clean close, a decode error, the peer resetting it, or the session
					// ending it. Without this each namespace keeps its refcount and the source never
					// detaches.
					for (path, advert) in std::mem::take(&mut request.live) {
						if let Some(id) = advert.id {
							let _ = self.this.stop_announce(path, id, false, false);
						}
					}

					let NamespaceSubscriptionState::Running { request, .. } =
						std::mem::replace(&mut self.state, NamespaceSubscriptionState::Done)
					else {
						unreachable!("matched above");
					};
					if let Ok(namespaces::Ended::Local) = res
						&& let Some(leaving) = self.this.unsubscribe_namespace(request)
					{
						self.state = NamespaceSubscriptionState::Leaving(leaving);
						continue;
					}
					return Poll::Ready(res);
				}
				NamespaceSubscriptionState::Leaving(leaving) => {
					ready!(leaving.poll(waiter));
					self.state = NamespaceSubscriptionState::Done;
					return Poll::Ready(Ok(namespaces::Ended::Local));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				NamespaceSubscriptionState::Done => panic!("NamespaceSubscription polled after it finished"),
			}
		}
	}
}

/// A request the session ended, read until the peer closes its half or the session ends.
struct Unsubscribe {
	session: Transport,
	/// Kept until then, since dropping a finished writer resets it.
	_writer: Option<Writer<crate::transport::boxed::SendStream, Version>>,
	reader: Reader<crate::transport::boxed::RecvStream, Version>,
	messages: super::request_stream::Messages,
	budget: kio::coop::Budget,
}

impl Unsubscribe {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		loop {
			ready!(self.budget.poll_yield(waiter));
			match ready!(self.messages.poll_next(&mut self.reader, waiter)) {
				Ok(Some(_)) => continue,
				Ok(None) | Err(_) => return Poll::Ready(()),
			}
		}
	}
}

impl Subscriber {
	/// Handle an incoming bidi stream dispatched by the session.
	///
	/// `peer` is what the peer declared in its SETUP, which the dispatcher awaited once
	/// before accepting streams: PUBLISH_NAMESPACE cannot be parsed without knowing whether
	/// the MoQ Cluster extension is on.
	pub fn handle_stream(
		&mut self,
		id: u64,
		body: ietf::Body,
		stream: Stream<Transport, Version>,
		peer: cluster::Peer,
	) -> Result<crate::util::BoxTask, Error> {
		let this = self.clone();
		let mut data = body.decoder(this.version);
		let task: crate::util::BoxTask = match id {
			ietf::Publish::ID => {
				let msg = match ietf::Publish::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::Publish, err));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received publish");
				// Owned, since the task outlives the body it was read from.
				let msg = msg.into_owned();
				let mut serve = tracks::ServePublish::new(this, stream, msg);
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(serve.poll(waiter)) {
						tracing::debug!(%err, "publish stream error");
					}
					Poll::Ready(())
				})
			}
			ietf::PublishNamespace::ID => {
				// A negotiated session that omits HOP_PATH fails the decode here, which
				// the dispatcher turns into the protocol violation the draft requires.
				let negotiated = ietf::Negotiated {
					cluster: peer.negotiated(),
				};
				let msg = match ietf::PublishNamespace::decode_body(&mut data, this.version, negotiated) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::PublishNamespace, err));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(message = ?msg, "received publish_namespace");
				let gate = crate::auth::Gate::new(
					this.auth.clone(),
					msg.track_namespace.clone(),
					crate::auth::Direction::Subscribe,
				);
				let incoming = IncomingNamespace { msg, peer, gate };
				let session = this.session.clone();
				let mut serve = ServePublishNamespace::new(this, stream, incoming);
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(serve.poll(waiter)) {
						// An advertisement update is decoded here rather than in the
						// dispatcher, so nothing else would surface a malformed one. The
						// cluster draft requires closing the session on those; a stream
						// the peer simply reset is not the peer's fault.
						if is_protocol_violation(&err) {
							session.close(
								super::error::to_session_code(&SessionError::from(&err)),
								err.to_string().as_ref(),
							);
						}
						tracing::debug!(%err, "publish_namespace stream error");
					}
					Poll::Ready(())
				})
			}
			_ => {
				tracing::warn!(id, "unexpected bidi stream type for subscriber");
				return Err(Error::UnexpectedStream);
			}
		};
		Ok(task)
	}

	/// Refuse a request whose AUTHORIZATION TOKEN repeats (section 8.9), which unlike any
	/// other decode error leaves the session open.
	fn reject_token(
		&self,
		stream: Stream<Transport, Version>,
		kind: request::Kind,
		err: DecodeError,
	) -> crate::util::BoxTask {
		let mut reject = super::token::rejection(stream, kind, err, self.version);
		Box::new(move |waiter: &kio::Waiter| {
			if let Err(err) = ready!(reject.poll(waiter)) {
				tracing::debug!(%err, "token refusal failed");
			}
			Poll::Ready(())
		})
	}

	/// Handle an incoming PUBLISH_NAMESPACE on its bidi stream.
	#[cfg(test)]
	async fn run_publish_namespace_stream(
		&mut self,
		stream: Stream<Transport, Version>,
		msg: ietf::PublishNamespace,
		peer: cluster::Peer,
	) -> Result<(), Error> {
		let gate = crate::auth::Gate::new(
			self.auth.clone(),
			msg.track_namespace.clone(),
			crate::auth::Direction::Subscribe,
		);
		let mut serve = ServePublishNamespace::new(self.clone(), stream, IncomingNamespace { msg, peer, gate });
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// [`PublishNamespaceUpdates`] awaited.
	#[cfg(test)]
	async fn run_publish_namespace_updates(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		path: &Path,
		held: Held,
		peer: cluster::Peer,
		attached: &mut Option<u64>,
		admission: Admission,
	) -> Result<Withdraw, Error> {
		let mut updates = PublishNamespaceUpdates::new(self, held, peer, admission);
		kio::wait(|waiter| updates.poll(waiter, self, stream, path, attached)).await
	}

	/// Retract an advertisement's route ahead of a withdrawal that waits on the peer, so a peer
	/// that stops reading cannot keep it routed. `attached` makes it once only. `ended` when
	/// the peer withdrew it, rather than the stream failing.
	fn release_announce(
		&mut self,
		path: &Path,
		attached: &mut Option<u64>,
		token: bool,
		ended: bool,
	) -> Result<(), Error> {
		if let Some(id) = attached.take() {
			self.stop_announce(path.clone(), id, token, ended)?;
		}
		Ok(())
	}

	/// Spend a peer's request ID, closing the session on one it already used.
	fn spend(&self, id: RequestId) -> Result<(), Error> {
		if let Err(err) = self.control.accept(id) {
			if matches!(err, Error::GoingAway) {
				return Err(err);
			}
			self.session.clone().close(
				super::error::to_session_code(&crate::SessionError::from(&err)),
				"invalid request ID",
			);
			return Err(err);
		}
		Ok(())
	}

	/// Buffer REQUEST_OK on the bidi stream.
	fn buffer_ok(&self, stream: &mut Stream<Transport, Version>) -> Result<(), Error> {
		stream.writer.buffer_message(
			ietf::RequestOk::ID,
			&ietf::RequestOk {
				largest: None,
				active: None,
			},
		)
	}

	/// Buffer the REQUEST_ERROR refusing a PUBLISH_NAMESPACE on the bidi stream that carries it.
	fn buffer_error(&self, stream: &mut Stream<Transport, Version>, err: &Error, reason: &str) -> Result<(), Error> {
		super::request_stream::buffer_error(
			&mut stream.writer,
			request::Kind::PublishNamespace,
			err,
			reason,
			self.version,
		)
	}
}

/// Whether the session's limit stopped covering `path`, for an announce it admitted.
fn poll_limited(
	auth: &crate::auth::Link,
	epoch: &mut u64,
	path: &Path,
	waiter: &kio::Waiter,
) -> Poll<crate::auth::Refusal> {
	let mut excluded = false;
	while let Poll::Ready(permit) = auth.poll_permit(crate::auth::Direction::Subscribe, epoch, waiter) {
		excluded = !permit.within_limit(path.as_str());
	}
	match excluded {
		true => Poll::Ready(crate::auth::Refusal {
			error: Error::Stream(crate::StreamError::Unauthorized),
			reason: crate::auth::unauthorized_reason(path),
		}),
		false => Poll::Pending,
	}
}

/// Serves an incoming PUBLISH_NAMESPACE on its bidi stream, from admitting it until its
/// advertisement ends on the wire.
struct ServePublishNamespace {
	this: Subscriber,
	/// `None` once it is taken apart to end the request.
	stream: Option<Stream<Transport, Version>>,
	state: ServeNamespaceState,
}

const SERVE_STREAM: &str = "the stream is only taken apart as the request ends";

enum ServeNamespaceState {
	/// Not polled yet.
	Start(IncomingNamespace),
	/// Waiting on the verdict for the announce's own token.
	Verifying {
		live: Box<LiveAnnounce>,
		verdict: crate::auth::RequestVerdict,
	},
	/// Admitted, running under what admitted it until either ends.
	Live(Box<LiveAnnounce>),
	/// Ending with a closed stream, once what is buffered goes out when `flush` (failing if
	/// it cannot).
	Close {
		flush: bool,
	},
	/// Waiting for the peer to acknowledge the close, whatever comes of it.
	Closing {
		closing: Option<crate::coding::Closing<crate::transport::boxed::SendStream, Version>>,
		_reader: Reader<crate::transport::boxed::RecvStream, Version>,
	},
	/// Delivering the last message, then ending with `result`.
	Deliver {
		deliver: super::request_stream::Deliver,
		result: Result<(), Error>,
	},
	Done,
}

/// An admitted PUBLISH_NAMESPACE: everything it does runs under what admitted it, its own
/// token's grant or the session's limit, either of which ending drops it wherever it waits.
struct LiveAnnounce {
	path: Path,
	peer: cluster::Peer,
	slot: Option<crate::auth::Hold>,
	/// Taken when the route attaches.
	advert: Option<Advertised>,
	/// What the peer advertised, taken when the updates start.
	cluster: Option<cluster::Advert>,
	/// Its own token's grant, when one admitted it.
	grant: Option<crate::auth::RequestGrant>,
	/// Whether the session's limit covers it, as of `epoch`, when no token admitted it.
	epoch: u64,
	/// Says the route is up.
	attached: Option<u64>,
	/// Says the OK went out, which decides how the peer is told.
	acked: bool,
	step: LiveStep,
}

#[cfg_attr(
	target_pointer_width = "64",
	expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")
)]
enum LiveStep {
	/// Attaching the route and answering.
	Attach,
	/// Flushing the answer.
	Ack,
	Updates(PublishNamespaceUpdates),
	/// Over, either way.
	Ended,
}

impl ServePublishNamespace {
	fn new(this: Subscriber, stream: Stream<Transport, Version>, incoming: IncomingNamespace) -> Self {
		Self {
			this,
			stream: Some(stream),
			state: ServeNamespaceState::Start(incoming),
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				ServeNamespaceState::Start(_) => {
					let ServeNamespaceState::Start(incoming) =
						std::mem::replace(&mut self.state, ServeNamespaceState::Done)
					else {
						unreachable!("matched above");
					};
					self.state = self.start(incoming)?;
				}
				ServeNamespaceState::Verifying { verdict, .. } => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					// The session closing or the peer withdrawing the announce withdraws the token.
					if self.this.session.poll_closed(waiter).is_ready()
						|| super::request_stream::poll_withdrawn(
							stream,
							super::request_stream::fin_cancels(self.this.version),
							waiter,
						)
						.is_ready()
					{
						self.state = ServeNamespaceState::Done;
						return Poll::Ready(Ok(()));
					}
					let verified = ready!(verdict.poll_grant(waiter));
					let ServeNamespaceState::Verifying { mut live, verdict } =
						std::mem::replace(&mut self.state, ServeNamespaceState::Done)
					else {
						unreachable!("matched above");
					};
					let admitted = crate::auth::RequestGrant::new(
						&self.this.runtime,
						verdict,
						verified,
						live.path.clone(),
						crate::auth::RequestKind::PublishNamespace,
						live.slot.clone(),
					);
					match admitted {
						Ok(grant) => {
							live.grant = Some(grant);
							self.state = ServeNamespaceState::Live(live);
						}
						Err(refusal) => {
							self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
							self.state = ServeNamespaceState::Close { flush: true };
						}
					}
				}
				ServeNamespaceState::Live(live) => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					// Polled first, so the announce never acts on authority that already ended.
					let ended = match &live.grant {
						Some(grant) => grant.poll_ended(waiter),
						None => poll_limited(&self.this.auth, &mut live.epoch, &live.path, waiter),
					};
					let lived = match ended {
						Poll::Ready(refusal) => Err(refusal),
						Poll::Pending => Ok(ready!(live.poll(&mut self.this, stream, waiter))),
					};
					// Whatever the body held goes with it, before the route does.
					live.step = LiveStep::Ended;

					// The route goes before anything waits on the peer, so a peer that stops reading
					// cannot keep it routed. A stream that detached mid-flight (a reflected update) has
					// nothing left to release.
					let token = live.grant.is_some();
					// Only the peer's own withdrawal ends the route; a failed stream loses it.
					let ended = matches!(lived, Ok(Ok(Withdraw::Done)));
					self.this
						.release_announce(&live.path, &mut live.attached, token, ended)?;

					let withdraw = match lived {
						Ok(withdraw) => withdraw?,
						Err(refusal) => {
							tracing::info!(path = %live.path, err = %refusal.error, reason = %refusal.reason, "announce no longer authorized");
							if !live.acked {
								self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
								self.state = ServeNamespaceState::Close { flush: true };
								continue;
							}
							// A lapsed token cancels the request, resetting what we send and stopping what we
							// read, so the publisher knows to announce again with a fresh one (moq-transport
							// sections 6.4.2.3 and 9.14). It takes any OK still buffered with it.
							if super::error::token_expired(&refusal.error) {
								let Stream { mut reader, writer } = self.stream.take().expect(SERVE_STREAM);
								reader.stop(super::error::EXPIRED_AUTH_TOKEN);
								writer.reset(super::error::EXPIRED_AUTH_TOKEN);
								self.state = ServeNamespaceState::Done;
								return Poll::Ready(Err(refusal.error));
							}
							// End the advertisement, leaving the session up: an OK cut short by the grant
							// ending is still buffered, and goes out ahead of the FIN.
							self.state = ServeNamespaceState::Deliver {
								deliver: super::request_stream::Deliver::new(),
								result: Err(refusal.error),
							};
							continue;
						}
					};
					self.state = match withdraw {
						Withdraw::Done => {
							self.state = ServeNamespaceState::Done;
							return Poll::Ready(Ok(()));
						}
						Withdraw::Close => ServeNamespaceState::Close { flush: false },
						Withdraw::Reject(refusal) => {
							self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
							ServeNamespaceState::Close { flush: true }
						}
						// Refused, then the advertisement ends, leaving the session up.
						Withdraw::Cancel(refusal) => {
							self.this.buffer_error(stream, &refusal.error, &refusal.reason)?;
							ServeNamespaceState::Deliver {
								deliver: super::request_stream::Deliver::new(),
								result: Ok(()),
							}
						}
					};
				}
				ServeNamespaceState::Close { flush } => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					if *flush {
						ready!(stream.writer.poll_flush(waiter))?;
					}
					let Stream { writer, reader } = self.stream.take().expect(SERVE_STREAM);
					self.state = ServeNamespaceState::Closing {
						closing: writer.closing().ok(),
						_reader: reader,
					};
				}
				ServeNamespaceState::Closing { closing, .. } => {
					if let Some(closing) = closing {
						let _ = ready!(closing.poll(waiter));
					}
					self.state = ServeNamespaceState::Done;
					return Poll::Ready(Ok(()));
				}
				ServeNamespaceState::Deliver { deliver, .. } => {
					let stream = self.stream.as_mut().expect(SERVE_STREAM);
					let delivered = ready!(deliver.poll(waiter, &mut stream.writer));
					let ServeNamespaceState::Deliver { result, .. } =
						std::mem::replace(&mut self.state, ServeNamespaceState::Done)
					else {
						unreachable!("matched above");
					};
					return Poll::Ready(delivered.and(result));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				ServeNamespaceState::Done => panic!("ServePublishNamespace polled after it finished"),
			}
		}
	}

	/// Decide what the request is owed before anything waits.
	fn start(&mut self, incoming: IncomingNamespace) -> Result<ServeNamespaceState, Error> {
		let IncomingNamespace { msg, peer, gate } = incoming;
		let this = &mut self.this;
		let stream = self.stream.as_mut().expect(SERVE_STREAM);
		if let Some(error) = super::namespace::refusal(&msg.track_namespace, this.version) {
			stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
			return Ok(ServeNamespaceState::Deliver {
				deliver: super::request_stream::Deliver::new(),
				result: Ok(()),
			});
		}
		let path = msg.track_namespace.to_owned();

		// A path that already contains our own Hop ID looped back. Reject it rather
		// than attaching a source we would then have to route around.
		let Some(advert) = this.route(msg.params.cluster.as_ref(), &peer) else {
			tracing::debug!(%path, "dropping reflected publish_namespace");
			this.buffer_error(
				stream,
				&Error::Stream(crate::StreamError::Unroutable),
				"route loops through this relay",
			)?;
			return Ok(ServeNamespaceState::Close { flush: true });
		};

		// Our authorization of the peer (the limit) admits an announce without a token, and
		// refuses one it does not cover: the peer learns at once rather than publishing into
		// nothing, and re-announces once its limit widens. An AUTHORIZATION TOKEN on the
		// announce goes to the application to verify for this announce alone (MoQ
		// request-token), even where the limit covers it, and a verified one is exempt from the
		// limit while it lasts.
		let token = match &msg.authorization_token {
			Some(token) if gate.token_decides() => Some(token.0.clone()),
			_ => None,
		};
		if token.is_none() && !this.auth.within_limit(crate::auth::Direction::Subscribe, path.as_str()) {
			tracing::debug!(%path, "refusing publish_namespace outside the limit");
			let reason = crate::auth::unauthorized_reason(&path);
			this.buffer_error(stream, &Error::Stream(crate::StreamError::Unauthorized), &reason)?;
			return Ok(ServeNamespaceState::Close { flush: true });
		}
		let slot: Option<crate::auth::Hold> = Some({
			let mut state = this.state.lock();
			match state.broadcasts.get(&path) {
				Some(entry) => entry._slot.clone(),
				None => std::sync::Arc::new(this.acquire_announce(&mut state)?),
			}
		});
		let live = Box::new(LiveAnnounce {
			path,
			peer,
			slot,
			advert: Some(advert),
			cluster: msg.params.cluster,
			grant: None,
			epoch: 0,
			attached: None,
			acked: false,
			step: LiveStep::Attach,
		});
		Ok(match token {
			None => ServeNamespaceState::Live(live),
			Some(token) => {
				let verdict = gate.verify(token, live.slot.clone());
				ServeNamespaceState::Verifying { live, verdict }
			}
		})
	}
}

impl LiveAnnounce {
	/// Attach the route, answer, and follow the advertisement's updates until it ends,
	/// ready with how.
	fn poll(
		&mut self,
		this: &mut Subscriber,
		stream: &mut Stream<Transport, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Withdraw, Error>> {
		loop {
			match &mut self.step {
				LiveStep::Attach => {
					let advert = self.advert.take().expect("the route attaches once");
					let admit = match self.grant {
						Some(_) => Admit::Token(self.slot.clone()),
						None => Admit::Session(self.slot.clone()),
					};
					match this.start_announce(self.path.clone(), advert, admit) {
						Ok(id) => self.attached = Some(id),
						Err(err) => return Poll::Ready(Ok(Withdraw::Reject(err.into()))),
					}
					// Buffered whole before its first wait, so however this is dropped from here, the
					// advertisement can still end on the wire.
					self.acked = true;
					this.buffer_ok(stream)?;
					self.step = LiveStep::Ack;
				}
				LiveStep::Ack => {
					ready!(stream.writer.poll_flush(waiter))?;
					// An endpoint updates an advertisement with REQUEST_UPDATE on the stream that
					// already carries it, so keep reading until the stream closes.
					self.step = LiveStep::Updates(PublishNamespaceUpdates::new(
						this,
						Held {
							cluster: self.cluster.take(),
						},
						self.peer,
						Admission {
							grant: self.grant.clone(),
							slot: self.slot.clone(),
						},
					));
				}
				LiveStep::Updates(updates) => {
					return updates.poll(waiter, this, stream, &self.path, &mut self.attached);
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				LiveStep::Ended => panic!("LiveAnnounce polled after it ended"),
			}
		}
	}
}

/// Reads advertisement updates off a live PUBLISH_NAMESPACE stream until it closes, ready
/// with how it ends, which the caller writes once the route is released.
///
/// `held` is what the peer advertised, kept current because a REQUEST_UPDATE carries
/// only what changed. Each one is answered with REQUEST_OK, or REQUEST_ERROR and a
/// closed stream when it cannot be applied, which withdraws the advertisement
/// (moq-transport Section 9.5.1).
struct PublishNamespaceUpdates {
	held: Option<cluster::Advert>,
	peer: cluster::Peer,
	admission: Admission,
	// A REQUEST_UPDATE carrying a fresh token refreshes the announce's request grant (MoQ
	// request-token); its verify is raced against the stream in the loop's single wait
	// (never a bare wait), so a peer ending the announce ends it whatever the acceptor
	// does, and the caller's guard ends it when the old grant does. Messages behind a
	// pending verdict wait in `renewal`, handled in order once it resolves.
	renewal: request_update::Renewal<(u64, ietf::Body)>,
	messages: super::request_stream::Messages,
	// Draft-22 only: the peer finished its send direction, which does not withdraw the
	// advertisement there, so stop reading and keep watching the writer.
	finished: bool,
	// Request IDs of updates queued behind a pending verdict, already spent.
	spent: std::collections::HashSet<RequestId>,
	// Each update re-routes in the origin and is answered, so a peer streaming them must
	// not hold the session's other tasks.
	budget: kio::coop::Budget,
	step: UpdateStep,
}

enum UpdateStep {
	/// Taking the next update, queued or off the stream.
	Next,
	/// Flushing the REQUEST_OK that answered one.
	Ack,
	/// Our send direction closed on a draft where the peer's FIN does not withdraw the
	/// advertisement: waiting for its close to settle.
	Closed,
}

impl PublishNamespaceUpdates {
	fn new(this: &Subscriber, held: Held, peer: cluster::Peer, admission: Admission) -> Self {
		Self {
			held: held.cluster,
			peer,
			admission,
			renewal: request_update::Renewal::default(),
			messages: super::request_stream::Messages::new(this.session.clone()),
			finished: false,
			spent: std::collections::HashSet::new(),
			budget: kio::coop::Budget::new(32),
			step: UpdateStep::Next,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &mut Subscriber,
		stream: &mut Stream<Transport, Version>,
		path: &Path,
		attached: &mut Option<u64>,
	) -> Poll<Result<Withdraw, Error>> {
		// What one turn of the loop resolved to.
		enum Turn {
			// A whole message off the stream, or one drained from the queue.
			Message(u64, ietf::Body),
			// The peer finished its send direction.
			Fin,
			// Our send direction closed (the peer stopped reading or reset it).
			WriterClosed(Result<(), Error>),
			// The read failed.
			Failed(Error),
			// A pending renewal's verdict resolved, for the update with this request id.
			Renewal(request_update::Verdict),
		}

		let Self {
			held,
			peer,
			admission,
			renewal,
			messages,
			finished,
			spent,
			budget,
			step,
		} = self;
		let token_grant = &admission.grant;
		loop {
			match step {
				UpdateStep::Next => {}
				UpdateStep::Ack => {
					ready!(stream.writer.poll_flush(waiter))?;
					*step = UpdateStep::Next;
					continue;
				}
				UpdateStep::Closed => {
					ready!(stream.writer.poll_closed(waiter))?;
					return Poll::Ready(Ok(Withdraw::Done));
				}
			}

			ready!(budget.poll_yield(waiter));
			// Handle one buffered update before reading the next, so answers stay in order.
			let turn = if let Some((id, body)) = renewal.next() {
				Turn::Message(id, body)
			} else if let Poll::Ready(result) = stream.writer.poll_closed(waiter) {
				Turn::WriterClosed(result)
			} else if let Poll::Ready(renewed) = renewal.poll(waiter) {
				Turn::Renewal(renewed)
			} else if *finished {
				return Poll::Pending;
			} else {
				// Keep reading while a verdict is pending, so a withdrawal still ends the
				// announce: a buffered update must not mask a later terminal.
				match ready!(messages.poll_next(&mut stream.reader, waiter)) {
					Ok(Some(super::request_stream::Framed(id, body))) => Turn::Message(id, body),
					Ok(None) => Turn::Fin,
					Err(err) => Turn::Failed(err),
				}
			};

			let (type_id, body) = match turn {
				// A non-terminal message read while a verdict is pending waits for it.
				Turn::Message(id, body) if renewal.pending() => {
					if id == ietf::PublishNamespaceUpdate::ID {
						// Its request ID is spent on arrival, so one dropped with the queue still moves
						// GOAWAY's cutoff past it.
						let update_id = ietf::RequestId::decode(&mut body.decoder(this.version), this.version)?;
						if let Err(err) = this.spend(update_id) {
							if matches!(err, Error::GoingAway) {
								return Poll::Ready(Ok(Withdraw::Cancel(crate::auth::Refusal {
									error: err,
									reason: "going away".to_string(),
								})));
							}
							return Poll::Ready(Err(err));
						}
						spent.insert(update_id);
					}
					// End this announce, never the session.
					match renewal.queue((id, body)) {
						Ok(()) => continue,
						Err(request_update::Overflow) => return Poll::Ready(Ok(Withdraw::Close)),
					}
				}
				Turn::Message(id, body) => (id, body),
				Turn::Fin => {
					if super::request_stream::fin_cancels(this.version) {
						return Poll::Ready(Ok(Withdraw::Done));
					}
					// The advertisement outlives the peer's send direction.
					*finished = true;
					continue;
				}
				// Already finished: the advertisement outlived the peer's send direction until now.
				Turn::WriterClosed(result) if *finished => return Poll::Ready(result.map(|()| Withdraw::Done)),
				Turn::WriterClosed(result) => {
					stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
					result?;
					if !super::request_stream::fin_cancels(this.version) {
						*step = UpdateStep::Closed;
						continue;
					}
					return Poll::Ready(Ok(Withdraw::Done));
				}
				Turn::Failed(err) => return Poll::Ready(Err(err)),
				Turn::Renewal(request_update::Verdict { verdict, grant: res }) => {
					// Only a token-authorized announce starts a renewal.
					let rg = token_grant.as_ref().expect("a renewal without a request grant");
					// On accept the old grant is dropped and the deadline re-armed (REQUEST_OK).
					let Err(refusal) = rg.renew(verdict, res) else {
						this.buffer_ok(stream)?;
						*step = UpdateStep::Ack;
						continue;
					};
					// Per draft-18 section 10.9.1, a refused or uncovered
					// renewal ends only this announce. Answer REQUEST_ERROR, then close the stream;
					// the session stays up and the old grant does not survive.
					return Poll::Ready(Ok(Withdraw::Cancel(refusal)));
				}
			};

			if type_id != ietf::PublishNamespaceUpdate::ID {
				// A repeated PUBLISH_NAMESPACE lands here too: a second request on the
				// stream is the base draft's duplicate request ID.
				tracing::warn!(type_id, "unexpected message on publish_namespace stream");
				return Poll::Ready(Err(Error::UnexpectedMessage));
			}

			let mut data = body.decoder(this.version);

			// An update spends its own request ID, even one refused below. A queued one was
			// spent when it arrived.
			let update_id = ietf::RequestId::decode(&mut body.decoder(this.version), this.version)?;
			if !spent.remove(&update_id)
				&& let Err(err) = this.spend(update_id)
			{
				if matches!(err, Error::GoingAway) {
					return Poll::Ready(Ok(Withdraw::Cancel(crate::auth::Refusal {
						error: err,
						reason: "going away".to_string(),
					})));
				}
				return Poll::Ready(Err(err));
			}
			let msg = match ietf::PublishNamespaceUpdate::decode_msg(&mut data, this.version) {
				// A token refusal rejects the update, which withdraws the advertisement as
				// any refused update does.
				Err(err) if super::token::refuses_request(&err) => {
					// Junk after the fields is fatal, which a token refusal must not hide.
					if !data.is_empty() {
						return Poll::Ready(Err(Error::WrongSize));
					}
					let refusal = crate::auth::Refusal {
						reason: super::token::reason(&err).to_string(),
						error: Error::Decode(err),
					};
					return Poll::Ready(Ok(Withdraw::Cancel(refusal)));
				}
				msg => msg?,
			};
			// Junk inside the declared size would otherwise be applied silently, which
			// is the one decode path that skipped the check the others make.
			if !data.is_empty() {
				return Poll::Ready(Err(Error::WrongSize));
			}

			// Cluster parameters and a token renewal can ride the same update, so apply the
			// routing first, for every update that carries it, before dealing with the token.
			// A different original publisher applies in place too: the origin drains what the
			// old one already serves and never splices the two. The parameters mean nothing on a
			// session that negotiated no extension, so they are ignored there.
			let carries_cluster = held.is_some() && (msg.hops.is_some() || msg.cost.is_some());
			*held = held.as_ref().map(|current| msg.apply(current));

			// Re-route only when the update actually changes the route (an omitted parameter
			// keeps its value, so a token-only update leaves it untouched). A path that now runs
			// through us is unusable, so detach rather than keep serving it; reading continues,
			// since this stream is the advertisement's only channel and a later clean path
			// arrives here or nowhere. Ending the stream is not ours to do: a peer MAY
			// legitimately send a path carrying our Hop ID when a redundant sibling shares it.
			let applied: Result<(), Error> = match carries_cluster {
				true => match this.route(held.as_ref(), peer) {
					None => {
						if let Some(id) = attached.take() {
							tracing::debug!(%path, "publish_namespace now loops back; detaching");
							let _ = this.stop_announce(path.clone(), id, token_grant.is_some(), false);
						}
						Ok(())
					}
					Some(advert) => {
						tracing::debug!(%path, hops = advert.route.hops.len(), cost = ?advert.route.cost, "publish_namespace update");
						match *attached {
							Some(id) => this.update_announce(path.clone(), id, advert),
							// Re-attach: a clean path replaced the reflected one we detached from.
							None => {
								// The grant still holds the slot it was admitted with, so reuse it.
								this.start_announce(path.clone(), advert, admission.admit())
									.map(|id| *attached = Some(id))
							}
						}
					}
				},
				false => Ok(()),
			};

			// An unroutable apply withdraws the announce whether or not a token also rides it.
			// The close is the withdrawal.
			if let Err(err) = applied {
				tracing::warn!(%path, %err, "publish_namespace update refused");
				return Poll::Ready(Ok(Withdraw::Reject(err.into())));
			}

			// A REQUEST_UPDATE carrying a fresh token refreshes the announce's request grant
			// (MoQ request-token), when the announce is token-authorized. The verify is not
			// waited on here: it becomes the pending renewal raced against the deadline above.
			// The routing above is already applied, so the renewal's answer (written when its
			// verdict resolves) is this update's single response, cluster parameters included.
			if let Some(token) = msg
				.authorization_token
				.filter(|_| this.auth.token_decides(crate::auth::Direction::Subscribe))
			{
				let Some(grant) = &token_grant else {
					// An announce is admitted by the session or by a token, and that never
					// changes, so a token here is refused rather than taken unread.
					return Poll::Ready(Ok(Withdraw::Cancel(crate::auth::Refusal {
						error: Error::Stream(crate::StreamError::NotSupported),
						reason: "AUTHORIZATION TOKEN on an announce admitted without one".to_string(),
					})));
				};
				renewal.verify(grant.verify_renewal(&this.auth, token.0));
				continue;
			}

			// No token rides this update: acknowledge it now.
			this.buffer_ok(stream)?;
			*step = UpdateStep::Ack;
		}
	}
}

impl Subscriber {
	/// Attach the route for one newly advertised namespace, returning the id that names
	/// this advertisement.
	///
	/// Pair with [`Self::stop_announce`].
	fn start_announce(&mut self, path: Path, advert: Advertised, admit: Admit) -> Result<u64, Error> {
		let mut state = self.state.lock();
		self.release_excluded(&mut state);
		let (token, slot) = match admit {
			Admit::Session(slot) => (false, slot),
			Admit::Token(slot) => (true, slot),
		};
		let id = state.next_advert;
		state.next_advert += 1;
		let existing = state.broadcasts.contains_key(&path);
		self.attach(&mut state, path.clone(), id, advert, slot, token)?;
		if !existing {
			return Ok(id);
		}
		let Some(entry) = state.broadcasts.get_mut(&path) else {
			return Ok(id);
		};
		// A token stands in for the limit, so a namespace the limit withheld attaches now.
		let attached = match token {
			true => self.reattach(&path, entry)?,
			false => None,
		};
		entry.tokens += usize::from(token);
		drop(state);
		if let Some(generation) = attached {
			self.serve_route(path, generation);
		}
		Ok(id)
	}

	/// Attach the route of a namespace the limit withheld, returning the generation
	/// to serve. `None` when it is attached already.
	fn reattach(&self, path: &Path, entry: &mut BroadcastState) -> Result<Option<u64>, Error> {
		if entry.dynamic.is_some() {
			return Ok(None);
		}
		let mut route = entry.route.clone();
		route.draining = self.draining.is_set();
		entry.dynamic = Some(self.forward(path, route.clone())?);
		// Stored as forwarded, so `drain_route` compares against what readers see.
		entry.route = route;
		entry.generation += 1;
		tracing::info!(route = %crate::path::Rooted(self.origin.root(), path), "namespace authorized again");
		Ok(Some(entry.generation))
	}

	/// Apply a changed advertisement `id` to a namespace that is already attached.
	///
	/// An update replaces the advertisement atomically: the refcount does not move,
	/// and no subscription is torn down merely because one arrived.
	fn update_announce(&mut self, path: Path, id: u64, advert: Advertised) -> Result<(), Error> {
		let mut state = self.state.lock();
		if !state.broadcasts.contains_key(&path) {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}
		self.attach(&mut state, path, id, advert, None, false)?;
		Ok(())
	}

	/// Create the announced route for one namespace, or record advertisement `id` against
	/// one that exists: added when new, replaced when it repeats.
	///
	/// This is the semantic heart of the mapping: a moq-transport namespace IS a
	/// prefix route, so a PUBLISH_NAMESPACE advertises the whole prefix and paths
	/// beneath it materialize on demand.
	///
	/// `slot` is one taken ahead for a new entry, and `token` exempts a new entry from
	/// the limit.
	fn attach(
		&self,
		state: &mut State,
		path: Path,
		id: u64,
		advert: Advertised,
		slot: Option<crate::auth::Hold>,
		token: bool,
	) -> Result<(), Error> {
		let Advertised { mut route } = advert;

		match state.broadcasts.entry(path.clone()) {
			Entry::Occupied(entry) => {
				let entry = entry.into_mut();
				// Another advertisement of a namespace the peer holds is the same stream.
				route.identity = entry.route.identity.clone();
				match entry.adverts.iter().position(|(advert, _)| *advert == id) {
					Some(index) => entry.adverts[index].1 = route,
					None => entry.adverts.push((id, route)),
				}
				// The newest advertisement stands, and an update to an older one changes
				// nothing. A repeat of the same identity re-prices in place and in-flight
				// tracks keep flowing.
				let (newest, route) = entry.adverts.last().expect("just recorded");
				if *newest == id {
					entry.route = route.clone();
					entry.route.draining = self.draining.is_set();
					if let Some((dynamic, _)) = &entry.dynamic {
						dynamic.update(entry.route.clone())?;
					}
				}
				Ok(())
			}
			Entry::Vacant(entry) => {
				// moq-transport carries no identity, so each namespace the peer advertises anew
				// is a stream of its own, even one it advertised before on this session.
				route.identity = Some(crate::identity::minted());
				let adverts = vec![(id, route.clone())];
				// A late arrival on a dying connection can't take over as primary.
				route.draining = self.draining.is_set();
				// A peer past its limits loses the session, not just this namespace.
				let slot = match slot {
					Some(slot) => slot,
					None => std::sync::Arc::new(self.take_announces(1)?),
				};
				// Outside the session's limit: held, not refused, so a wider limit can attach
				// it while the peer still advertises it. Only a NAMESPACE entry gets here
				// outside it: nothing can refuse one, and the peer never repeats it. A
				// PUBLISH_NAMESPACE the limit does not cover is refused before it attaches.
				if !token && !self.auth.within_limit(crate::auth::Direction::Subscribe, path.as_str()) {
					tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "withholding announce outside the limit");
					entry.insert(BroadcastState {
						route: route.clone(),
						adverts,
						dynamic: None,
						generation: 0,
						tokens: usize::from(token),
						live: Default::default(),
						_slot: slot,
					});
					return Ok(());
				}
				// Propagates Error::Stream(StreamError::Unauthorized) if the namespace is out of scope.
				let dynamic = self.forward(&path, route.clone())?;

				entry.insert(BroadcastState {
					route: route.clone(),
					adverts,
					dynamic: Some(dynamic),
					generation: 0,
					tokens: usize::from(token),
					live: Default::default(),
					_slot: slot,
				});

				tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "announce");
				self.serve_route(path, 0);

				Ok(())
			}
		}
	}

	/// Take one slot of the session's announce cap. A peer past it loses the session.
	fn acquire_announce(&self, state: &mut State) -> Result<crate::session::Slot, Error> {
		self.release_excluded(state);
		self.take_announces(1)
	}

	/// Take `count` slots of the announce cap, closing the session of a peer past it. The
	/// caller ran [`Self::release_excluded`] under the same lock.
	fn take_announces(&self, count: usize) -> Result<crate::session::Slot, Error> {
		self.announces.take(count).inspect_err(|err| {
			self.session.clone().close(
				super::error::to_session_code(&crate::SessionError::from(err)),
				"too many announcements",
			);
		})
	}

	/// Land the peer's route in the origin, with a slot for each place past the first it is filed
	/// at, as [`Self::acquire_announce`] takes for the first.
	fn forward(
		&self,
		path: &Path,
		route: crate::origin::RouteInfo,
	) -> Result<(crate::origin::Claim, crate::session::Slot), Error> {
		let more = self.origin.places(path).saturating_sub(1);
		let slots = self.take_announces(more)?;
		Ok((self.origin.forward(path, route)?, slots))
	}

	/// Release advertisement `id` of `path`, closing its sources when it was the last.
	/// `token` says its own request token authorized it.
	fn stop_announce(&mut self, path: Path, id: u64, token: bool, ended: bool) -> Result<(), Error> {
		let mut state = self.state.lock();

		match state.broadcasts.entry(path.clone()) {
			Entry::Occupied(mut entry) => {
				let state = entry.get_mut();
				let Some(index) = state.adverts.iter().position(|(advert, _)| *advert == id) else {
					return Err(Error::Stream(crate::StreamError::NotFound));
				};
				state.adverts.remove(index);
				state.tokens -= usize::from(token);
				if state.adverts.is_empty() {
					tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "unannounced");
					// Dropping the entry retracts the route (its announcement drops) and
					// closes its sources (its token closes). Readers see it end only when
					// the peer withdrew it; otherwise it goes offline.
					let state = entry.remove();
					if ended && let Some((dynamic, _)) = state.dynamic {
						dynamic.ended();
					}
					return Ok(());
				}
				if index == state.adverts.len() {
					// An older advert takes over at the route's current liveness.
					let (_, newest) = state.adverts.last().expect("not empty");
					let mut restored = newest.clone();
					restored.draining = state.route.draining;
					if restored != state.route {
						state.route = restored;
						if let Some((dynamic, _)) = &state.dynamic {
							dynamic.update(state.route.clone())?;
						}
					}
				}
				if state.tokens == 0
					&& state.dynamic.is_some()
					&& !self.auth.within_limit(crate::auth::Direction::Subscribe, path.as_str())
				{
					// The last token that stood in for the limit is gone: hold the route back.
					tracing::info!(route = %crate::path::Rooted(self.origin.root(), &path), "namespace no longer authorized");
					state.dynamic = None;
					state.live = Default::default();
				}
			}
			Entry::Vacant(_) => return Err(Error::Stream(crate::StreamError::NotFound)),
		};

		Ok(())
	}

	/// Ready once `tasks` run to their own end, or the session dies.
	///
	/// A retraction does not disturb subscriptions already in flight: what ended
	/// takes no new work, but the work it started finishes.
	fn poll_drain(&self, tasks: &mut TaskSet, waiter: &kio::Waiter) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		tasks.poll(waiter)
	}

	/// Rank one attached route last (the peer sent a GOAWAY or is stale), or not (it is
	/// live again): every other candidate outranks a draining one while it stays
	/// selectable as the last path, at its real cost.
	fn drain_route(&self, path: &Path, draining: bool) {
		let mut state = self.state.lock();
		let Some(entry) = state.broadcasts.get_mut(path) else {
			return;
		};
		if entry.route.draining == draining {
			return;
		}
		entry.route.draining = draining;
		if let Some((dynamic, _)) = &entry.dynamic {
			let _ = dynamic.update(entry.route.clone());
		}
	}

	/// Serve one minted source's track requests; see [`RunBroadcast`].
	#[cfg(test)]
	async fn run_broadcast(
		&self,
		path: Path,
		source: crate::model::broadcast::SourceGuard,
		broadcast: broadcast::Requests,
		route: Option<kio::Consumer<()>>,
	) {
		let handlers = crate::model::broadcast::SourceHandlers::new(broadcast);
		let mut run = RunBroadcast::new(self.clone(), path, source, handlers, route);
		kio::wait(|waiter| kio::Task::poll(&mut run, waiter)).await
	}

	/// Answer the source's listings while anyone lists it, from a SUBSCRIBE_TRACKS covering
	/// it; a failed listing ends its readers, which ask again.
	fn poll_listing(
		&self,
		path: &Path,
		lister: &std::sync::Arc<broadcast::Lister>,
		listening: &mut Option<tracks::Listening>,
		waiter: &kio::Waiter,
	) {
		loop {
			match listening {
				None => {
					if !matches!(lister.poll_wanted(waiter), Poll::Ready(Ok(()))) {
						return;
					}
					*listening = Some(self.listen(path.to_owned(), lister.clone()));
				}
				Some(_) if lister.poll_unwanted(waiter).is_ready() => {
					*listening = None;
					lister.clear();
				}
				Some(current) => match current.poll_failed(waiter) {
					Poll::Ready(err) => {
						*listening = None;
						lister.abort(err);
					}
					Poll::Pending => return,
				},
			}
		}
	}

	/// Serve one track request; see [`RunSubscribe`].
	#[cfg(test)]
	pub(super) async fn run_subscribe(
		&mut self,
		broadcast_path: Path,
		broadcast: broadcast::Requests,
		route: Option<kio::Consumer<()>>,
		request: track::Request,
	) {
		let mut run = RunSubscribe::new(self.clone(), broadcast_path, broadcast, route, request);
		kio::wait(|waiter| kio::Task::poll(&mut run, waiter)).await
	}

	/// Subscribe upstream for `target`, until the subscription ends; see [`SubscribeOnce`].
	#[cfg(test)]
	async fn subscribe_once(
		&mut self,
		broadcast_path: &Path,
		track_name: &str,
		target: Target,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Option<Idle> {
		let mut once = SubscribeOnce::new(self, broadcast_path, track_name, target, gate);
		kio::wait(|waiter| once.poll(waiter, self, broadcast_path, track_name, group_fetches)).await
	}
}

/// Serves materialization requests for one announced namespace: mints a source per
/// requested path and serves its track requests until the route is retracted or the
/// session dies. Tracks in flight at a retraction run to their own end, unless the
/// announce was what authorized them.
struct RunRoute {
	this: Subscriber,
	path: Path,
	generation: u64,
	broadcasts: TaskSet,
	/// The auth limit's epoch last seen.
	epoch: u64,
	/// Retracted or torn down: no request will ever arrive again, but the broadcasts
	/// already served keep their tracks in flight.
	draining: bool,
	/// Whether the route last ranked as draining, or `None` before the first pass, which
	/// sets it from the signal: it may have moved since the route attached.
	demoted: Option<bool>,
}

impl RunRoute {
	fn new(this: Subscriber, path: Path, generation: u64) -> Self {
		Self {
			this,
			path,
			generation,
			broadcasts: TaskSet::owned(),
			epoch: 0,
			draining: false,
			demoted: None,
		}
	}

	/// The next source requested under the route, or `None` once the route or the session
	/// is gone.
	fn poll_requested(&mut self, waiter: &kio::Waiter) -> Poll<Option<Result<crate::origin::Request, Error>>> {
		let this = &self.this;
		let path = &self.path;
		if this.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(None);
		}
		// A draining peer usually stops publishing namespaces, and a stale one says
		// nothing at all, so react to the signal itself; waiting for another message would
		// leave the route primary until the session finally closed.
		let mut last = self.demoted.unwrap_or_else(|| !this.draining.is_set());
		while let Poll::Ready(draining) = this.draining.poll_changed(waiter, last) {
			last = draining;
		}
		// Every pass, not only on an observed change: a namespace attached since the last one
		// sampled the signal itself, possibly mid-flip.
		this.drain_route(path, last);
		self.demoted = Some(last);
		// A limit that no longer covers the namespace holds the route back as a
		// retraction would, closing its sources. Tracks in flight end on their
		// own gates, with `Unauthorized`.
		while (this.auth)
			.poll_permit(crate::auth::Direction::Subscribe, &mut self.epoch, waiter)
			.is_ready()
		{}
		// The route lives in the entry: stop_announce removing it retracts
		// the route, and this loop ends with it.
		let mut state = this.state.lock();
		this.release_excluded(&mut state);
		let Some(entry) = state.broadcasts.get_mut(path) else {
			return Poll::Ready(None);
		};
		if entry.generation != self.generation {
			return Poll::Ready(None);
		}
		match &mut entry.dynamic {
			Some((dynamic, _)) => dynamic
				.poll_requested(waiter)
				.map(|request| Some(request.ok_or(crate::Error::Closed))),
			None => Poll::Ready(None),
		}
	}
}

impl kio::Task for RunRoute {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if self.draining {
				return self.this.poll_drain(&mut self.broadcasts, waiter);
			}
			let request = match self.poll_requested(waiter) {
				Poll::Ready(Some(Ok(request))) => request,
				Poll::Ready(Some(Err(_)) | None) => {
					self.draining = true;
					continue;
				}
				// The children never end the wait; a `Ready` from them just means they're
				// drained until the next submission.
				Poll::Pending => {
					let _ = self.broadcasts.poll(waiter);
					return Poll::Pending;
				}
			};

			let this = &self.this;
			let path = &self.path;
			// The request path is absolute; the wire (and our origin handle) speak
			// paths relative to the session's root.
			let requested = match request.path().strip_prefix(this.origin.root()) {
				Some(requested) => requested.clone(),
				None => continue,
			};
			// The source takes new tracks only while the peer still selects that identity.
			let validity = {
				let state = this.state.lock();
				let entry = state
					.broadcasts
					.get(path)
					.filter(|entry| entry.generation == self.generation);
				entry
					.and_then(|entry| entry.dynamic.as_ref().map(|(dynamic, _)| dynamic))
					.map(|route| crate::model::broadcast::RequestValidity::for_source(route, request.path()))
					.unwrap_or_else(|| {
						crate::model::broadcast::RequestValidity::token(Some(kio::Producer::new(()).consume()))
					})
			};
			let source = crate::model::broadcast::SourceGuard::new(
				this.origin.create_source(requested.clone(), validity),
				false,
			);
			// The handlers exist before the requester sees the source, so what it asks
			// for before `RunBroadcast` first polls queues instead of failing `NotFound`,
			// and its listing waits for the peer's.
			let handlers = crate::model::broadcast::SourceHandlers::new(source.requests());
			request.serve(&*source);

			// The namespace's token closes the source as it is retracted. If it was
			// retracted since the accept, close it here as that retraction would have,
			// and still serve what it took on: tracks subscribed since carry on.
			let route = this
				.state
				.lock()
				.broadcasts
				.get(path)
				.filter(|entry| entry.generation == self.generation)
				.map(|entry| entry.live.consume());
			if route.is_none() {
				source.close();
			}

			self.broadcasts
				.push(RunBroadcast::new(this.clone(), requested, source, handlers, route));
		}
	}
}

/// Serves one minted source's track requests, taken through its `broadcast` handler,
/// until it closes: its namespace is retracted (`route` closes), the peer stops
/// selecting its identity, nothing holds it any more, or the session dies.
pub(super) struct RunBroadcast {
	datagrams: broadcast::DatagramRequests,
	this: Subscriber,
	path: Path,
	source: crate::model::broadcast::SourceGuard,
	broadcast: broadcast::Requests,
	route: Option<kio::Consumer<()>>,
	subscribes: TaskSet,
	/// Answers the source's listings with the peer's tracks, while anyone lists it.
	lister: std::sync::Arc<broadcast::Lister>,
	listening: Option<tracks::Listening>,
	/// The broadcast closed: no new tracks, but those in flight run to their own end.
	draining: bool,
}

impl RunBroadcast {
	pub(super) fn new(
		mut this: Subscriber,
		path: Path,
		source: crate::model::broadcast::SourceGuard,
		handlers: crate::model::broadcast::SourceHandlers,
		route: Option<kio::Consumer<()>>,
	) -> Self {
		this.validity = handlers.tracks.validity().clone();
		let lister = std::sync::Arc::new(handlers.lister);
		Self {
			this,
			path,
			source,
			datagrams: handlers.datagrams,
			broadcast: handlers.tracks,
			route,
			subscribes: TaskSet::owned(),
			lister,
			listening: None,
			draining: false,
		}
	}

	/// Close this broadcast's source when the session ends.
	pub(super) fn close_source(&self) {
		self.source.close();
	}

	/// The next track requested of the source, or `None` once the session is gone.
	fn poll_requested(&mut self, waiter: &kio::Waiter) -> Poll<Option<Result<track::Request, Error>>> {
		if self.this.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(None);
		}
		self.this
			.poll_listing(&self.path, &self.lister, &mut self.listening, waiter);
		loop {
			while let Poll::Ready(Ok(request)) = self.datagrams.poll_requested(waiter) {
				if self.this.session.max_datagram_size() == 0 {
					request.reject(Error::Stream(crate::StreamError::NotSupported));
					continue;
				}
				let key = (self.path.clone(), request.name().into());
				let consumer = self.source.consume();
				match consumer.track(request.name()) {
					Ok(track) => {
						self.subscribes
							.push(Requested::new(self.this.clone(), key, track, request));
					}
					Err(err) => request.reject(err),
				}
			}
			if let Poll::Ready(next) = self.broadcast.poll_requested_track(waiter) {
				return Poll::Ready(Some(next));
			}
			if self
				.route
				.as_ref()
				.is_some_and(|route| route.poll_closed(waiter).is_ready())
			{
				self.source.close();
				continue;
			}
			// Nothing holds the source and no track is on its way: retire it, so
			// what the session keeps for the path goes with the fronts that used
			// it. Declined when a holder or a track got there first, so look again.
			if self.source.poll_unheld(waiter).is_pending() {
				return Poll::Pending;
			}
			self.source.close_unheld();
		}
	}
}

impl kio::Task for RunBroadcast {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if self.draining {
				return self.this.poll_drain(&mut self.subscribes, waiter);
			}
			let next = match self.poll_requested(waiter) {
				Poll::Ready(next) => next,
				Poll::Pending => {
					let _ = self.subscribes.poll(waiter);
					return Poll::Pending;
				}
			};
			match next {
				Some(Ok(request)) => {
					let mut run = RunSubscribe::new(
						self.this.clone(),
						self.path.clone(),
						self.broadcast.clone(),
						self.route.clone(),
						request,
					);
					run.source = Some((*self.source).clone());
					self.subscribes.push(run);
				}
				Some(Err(err)) => {
					tracing::debug!(%err, "broadcast closed");
					drop(self.listening.take());
					self.draining = true;
				}
				// Session gone.
				None => return Poll::Ready(()),
			}
		}
	}
}

/// Serves one track request: admits it, then learns the track from TRACK_STATUS or
/// subscribes to it, keeping the copy lingering between subscriptions until nobody
/// wants it.
struct RunSubscribe {
	source: Option<broadcast::Producer>,
	this: Subscriber,
	broadcast_path: Path,
	track_name: String,
	/// Held for the subscription's lifetime but never watched: the broadcast ending
	/// is a retraction, which does not disturb a subscription the scope allows.
	_broadcast: broadcast::Requests,
	/// Holds the session busy while the request waits on authorization or TRACK_STATUS.
	/// Past that, only a subscription or a fill counts.
	setup: Option<crate::session::Working>,
	/// Subscribe only to what our grant covers, and cancel once it no longer
	/// does, leaving the rest of the session alone.
	gate: crate::auth::Gate,
	/// Group FETCHes for cache misses: standalone, so they outlive each subscription.
	group_fetches: TaskSet,
	step: RunStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
enum RunStep {
	/// Waiting for the gate to admit the request. Nobody wanting the track any more ends a
	/// wait on a token that may never be answered.
	Admit(Option<track::Request>),
	Status(TrackStatus),
	Linger(Linger),
	Subscribe(SubscribeOnce),
}

impl RunSubscribe {
	fn new(
		this: Subscriber,
		broadcast_path: Path,
		broadcast: broadcast::Requests,
		// Open while the namespace stays announced and authorized, which its own token may
		// have done in place of the scope. `None` once retracted.
		route: Option<kio::Consumer<()>>,
		request: track::Request,
	) -> Self {
		let setup = Some(this.session.work().start());
		let (auth, path, direction) = (
			this.auth.clone(),
			broadcast_path.clone(),
			crate::auth::Direction::Subscribe,
		);
		let gate = match route {
			Some(live) => crate::auth::Gate::announced(auth, path, direction, live),
			None => crate::auth::Gate::new(auth, path, direction),
		};
		Self {
			source: None,
			this,
			broadcast_path,
			track_name: request.name().to_owned(),
			_broadcast: broadcast,
			setup,
			gate,
			group_fetches: TaskSet::owned(),
			step: RunStep::Admit(Some(request)),
		}
	}
}

impl Drop for RunSubscribe {
	fn drop(&mut self) {
		// Until setup hands the request to State, a session abort cannot find
		// it there. In particular, opening a stream may still be waiting for credit.
		let request = match &mut self.step {
			RunStep::Admit(request) => {
				let Some(request) = request.take() else { return };
				request
			}
			RunStep::Subscribe(once) => {
				let target = match std::mem::replace(&mut once.step, OnceStep::Done) {
					OnceStep::Adopt { target, .. }
					| OnceStep::Replace { target, .. }
					| OnceStep::Open { target, .. }
					| OnceStep::Write { target, .. } => target,
					_ => return,
				};
				let Target::Request(request) = target else { return };
				request
			}
			RunStep::Status(TrackStatus {
				step: StatusStep::Learn(status),
				..
			}) => match std::mem::replace(&mut status.step, LearnStep::Done) {
				LearnStep::Open { asked, .. }
				| LearnStep::Response { asked, .. }
				| LearnStep::Answered { asked, .. }
				| LearnStep::Fetching { asked, .. } => asked.request,
				_ => return,
			},
			_ => return,
		};
		let err = self
			.this
			.session
			.closing()
			.cause(crate::Version::ietf(self.this.version))
			.unwrap_or(Error::Session(SessionError::Cancel));
		request.reject(err);
	}
}

impl kio::Task for RunSubscribe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.step {
				RunStep::Admit(request) => {
					let pending = request.as_mut().expect("admitted once");
					let admitted = match self.gate.poll_ready(waiter) {
						Poll::Ready(()) => Some(self.gate.poll_denied(waiter).is_pending()),
						Poll::Pending => {
							ready!(crate::util::poll_unwanted(&mut pending.demand(), waiter));
							None
						}
					};
					match admitted {
						Some(true) => {}
						Some(false) => {
							request
								.take()
								.expect("admitted once")
								.reject(Error::Stream(crate::StreamError::Unauthorized));
							return Poll::Ready(());
						}
						None if pending.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => {
							return Poll::Ready(());
						}
						// Demand returned in the gap.
						None => continue,
					}
					let request = request.take().expect("admitted once");
					// Data streams wait on the alias bound by SUBSCRIBE_OK, so leave the model
					// request pending until its immutable track metadata is known.
					//
					// Demand with nobody subscribing (fetches, or a TRACK_STATUS downstream) learns
					// the track from TRACK_STATUS rather than a SUBSCRIBE: a finished track refuses
					// one, and one made only to learn the track races the fetches it was for. So
					// does a bounded subscription, which may read only history below the Largest
					// Object the status reports, as a fetch would: `Linger` subscribes once it
					// reaches past that.
					self.step = match request.subscription() {
						subscription
							if subscription.as_ref().is_none_or(|subscription| {
								subscription.ranges.is_empty()
									|| subscription.start().is_some() && subscription.end().is_some()
							}) =>
						{
							RunStep::Status(TrackStatus::new(&self.this, request))
						}
						_ => {
							// `SubscribeOnce` counts the subscription itself.
							self.setup = None;
							RunStep::Subscribe(SubscribeOnce::new(
								&self.this,
								&self.broadcast_path,
								&self.track_name,
								Target::Request(request),
								&self.gate,
							))
						}
					};
				}
				RunStep::Status(status) => {
					let Some(idle) = ready!(status.poll(
						waiter,
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						&mut self.group_fetches,
						&mut self.gate,
					)) else {
						return Poll::Ready(());
					};
					self.setup = None;
					self.step = RunStep::Linger(Linger::new(&self.this, idle));
				}
				RunStep::Linger(linger) => {
					let Some(next) = ready!(linger.poll(
						waiter,
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						&mut self.group_fetches,
						&mut self.gate,
					)) else {
						return Poll::Ready(());
					};
					// `SubscribeOnce` counts the subscription itself.
					self.setup = None;
					self.step = RunStep::Subscribe(SubscribeOnce::new(
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						Target::Resume(next),
						&self.gate,
					));
				}
				RunStep::Subscribe(once) => {
					once.source = self.source.clone();
					let Some(idle) = ready!(once.poll(
						waiter,
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						&mut self.group_fetches,
					)) else {
						return Poll::Ready(());
					};
					self.step = RunStep::Linger(Linger::new(&self.this, idle));
				}
			}
		}
	}
}

/// How a listed track's handoff ended without a subscription to adopt.
enum Abandon {
	Failed(Error),
	Unused,
}

/// What ended the wait for a SUBSCRIBE's answer. A publisher can be serving before its
/// SUBSCRIBE_OK reaches us, since the data streams are independent of the request stream.
/// Waiting for the response alone would miss the local side going away in that window and
/// leave the publisher serving a track nobody reads, which is the leak this whole path
/// exists to close. The broadcast ending is not a local side going away: a retraction does
/// not disturb subscriptions already in flight, and this one is.
enum AnswerWait {
	Response(Result<Answer, Error>),
	Unused,
	/// `abort` already rejected the parked request.
	Gone,
}

/// One event ends an Established subscription: the last subscriber leaving, or the
/// publisher's PUBLISH_DONE. The broadcast ending does not: a retraction does not disturb
/// subscriptions already in flight.
enum ServeEnd {
	Idle,
	Revoked,
	Done(Result<ietf::PublishDone<'static>, Error>),
	Fill(track::FillGroups),
	/// An update to send, and the bounds it asks for once its range changed.
	Update(RequestId, Update, WireBounds),
	Invalid(Error),
	/// An update failed to go out.
	Failed(Error),
	/// The peer refuses range updates, and the readers want more than the subscription
	/// covers: it gives way to a new SUBSCRIBE.
	Reopen,
}

/// Subscribes upstream for a target, until the subscription ends: `Some` once nobody
/// subscribes any more or the track ended, with the copy kept for [`Linger`], `None` once
/// it failed.
struct SubscribeOnce {
	source: Option<broadcast::Producer>,
	key: tracks::TrackKey,
	/// This request's own view of the track's gate, which a resumed subscription's token
	/// binds to.
	gate: crate::auth::Gate,
	_working: crate::session::Working,
	validity: crate::model::broadcast::RequestValidity,
	plan: Plan,
	step: OnceStep,
}

/// What a subscription asks for, resolved against the copy as it starts.
struct Plan {
	/// The aggregate asked for.
	subscription: Option<track::Subscription>,
	start: Option<u64>,
	join: Join,
	/// A live join delivers nothing below the group SUBSCRIBE_OK names as Largest; the
	/// copy's fills fetch an earlier start's groups. An absolute start keeps its requested
	/// prefix even if the answer arrives late.
	live: bool,
}

impl Plan {
	/// What `target` asks for. A live join leaves the history beside it to a range update,
	/// so a peer that `refuses_ranges` is asked for both at once.
	fn new(target: &Target, version: Version, refuses_ranges: bool) -> Self {
		let subscription = target.subscription();
		let start = subscription.as_ref().and_then(|subscription| match refuses_ranges {
			true => wire_bounds(subscription, None).0,
			false => wire_start(subscription),
		});
		let join = subscribe_join(start, subscription.as_ref().and_then(|s| s.end()), version);
		Self {
			live: !matches!(join.filter, Filter::Absolute { .. }),
			subscription,
			start,
			join,
		}
	}
}

/// The request stream a subscription holds, and what it registered under its ID.
struct OnceRequest {
	id: RequestId,
	stream: Stream<Transport, Version>,
	messages: super::request_stream::Messages,
	/// The fill registered for the join's head.
	fill: kio::Producer<Fill>,
	/// What an adopted subscription's token earned, handed back with it when it pauses.
	token_grant: Option<crate::auth::RequestGrant>,
}

/// What the request went out with.
struct Sent {
	/// The revision of the session credential it carries, if any.
	credential: Option<u64>,
	priority: i8,
	new_group: Option<u64>,
	properties_wanted: bool,
}

/// A request waiting for its answer.
struct Answering {
	req: OnceRequest,
	/// The resumed subscription's alias, properties, and owed answers, when resuming one.
	held: Option<tracks::Resumed>,
	/// The lingering copy being subscribed again. A request's target is parked in the
	/// session's state instead, where a session abort can reject it.
	resumed: Option<Idle>,
	sent: Sent,
}

/// An Established subscription and the request stream it rides.
struct Serving {
	req: OnceRequest,
	live: Established,
}
enum OnceStep {
	/// Waiting for a listed track's paused subscription to be handed over.
	Adopt {
		target: Target,
		handoff: kio::Shared<tracks::Handoff>,
	},
	/// Cancelling a listed track's paused subscription, which the peer would refuse to resume
	/// with another range, before opening a fresh one: draft-18 allows one per track.
	Replace { target: Target, cancelling: Cancelling },
	/// Opening a fresh request stream.
	Open {
		target: Target,
		open: crate::transport::open::Open,
	},
	/// Writing the SUBSCRIBE, or the update resuming a held subscription.
	Write {
		target: Target,
		req: OnceRequest,
		held: Option<tracks::Resumed>,
	},
	/// Waiting for the answer, flushing the request meanwhile.
	Answer(Answering),
	/// Abandoned before the answer: cancelling the request while the fetches it drives go
	/// on, then lingering again with the resumed copy, unless the session took it.
	Abandon {
		cancelling: Cancelling,
		resumed: Option<Idle>,
	},
	/// Refused: cancelling the request, then failing.
	Refuse(Cancelling),
	/// Established, until one event ends it.
	Serve(Serving),
	/// The publisher ended it with `end`: waiting for the data streams it opened.
	Settle {
		serving: Serving,
		settle: Settle,
		fill: kio::Producer<Fill>,
		count: u64,
		end: Result<(), Error>,
	},
	/// The publisher finished the track and its stream tail settled; keep the alias until
	/// datagrams received with the end route.
	Datagrams {
		serving: Serving,
		routed: kio::Consumer<()>,
	},
	/// Walking away from it: cancelling the request while the fetches it drives go on, then
	/// lingering with the copy unless the session took it or our grant stopped covering it.
	Cancel {
		cancelling: Cancelling,
		live: Option<Established>,
	},
	/// Over: polled no more.
	Done,
}

/// Where one poll of a [`SubscribeOnce`] step leaves it.
enum Flow {
	/// On to this step at once.
	Next(OnceStep),
	/// Waiting in this step.
	Wait(OnceStep),
	/// Over, with the copy to linger if any.
	Ready(Option<Idle>),
}

/// What an event of the Established subscription leads to.
enum Served {
	Continue,
	Ended(Ending),
	/// The publisher ended it, and its data streams are still to be accounted for.
	Settle {
		settle: Settle,
		fill: kio::Producer<Fill>,
		count: u64,
		end: Result<(), Error>,
	},
}

/// How an Established subscription ended, which decides what becomes of its request and
/// its copy.
enum Ending {
	/// Nobody wants it any more: a listed track's subscription pauses, any other is
	/// cancelled, and the copy lingers.
	Idle,
	/// It failed here with `err`: the request is cancelled, and the copy lingers unless our
	/// grant stopped covering it.
	Cancelled { err: Error, revoked: bool },
	/// The request ended with the publisher's end, or by failing to go out: a FIN is all we
	/// owe. A track the publisher finished (`Ok`) lingers for its history's fills.
	Closed(Result<(), Error>),
}

/// An Established subscription, from its answer to its end.
struct Established {
	alias: u64,
	properties: ietf::Properties,
	/// The answer's Largest Location.
	largest: Option<ietf::Location>,
	timing: Option<Timescale>,
	track: track::Producer,
	dynamic: track::Requests,
	/// Forwards the track's datagrams, when the session carries them.
	shared: Option<Shared>,
	/// The copy already holds the track: it is current again up to the answer's Largest
	/// Location once the join's head lands or a newer group does, since leaving cut the
	/// group it was in.
	resuming: Option<Option<track::Position>>,
	/// The joining FETCH, until it is done with.
	fetching: Option<JoiningTask>,
	/// The NEW_GROUP_REQUEST last sent, the SUBSCRIBE's included. It stays outstanding
	/// until the Largest Group reaches it, and joins meanwhile ask for the same group.
	requested: Option<u64>,
	dynamic_groups: bool,
	/// Whether the track's consumers want it.
	wanted: bool,
	/// The subscriber priority upstream holds, and the one the aggregate now asks for.
	sent_priority: i8,
	priority: i8,
	sent_bounds: WireBounds,
	wanted_bounds: WireBounds,
	/// The group a live join started at: the Largest its SUBSCRIBE_OK named, or group 0 when
	/// it named none, since the publisher had nothing yet. `None` for a SUBSCRIBE with a start.
	joined: Option<u64>,
	/// REQUEST_UPDATEs sent and not yet answered.
	unanswered: u64,
	/// Whether the last REQUEST_UPDATE sent changed the range.
	updated_range: bool,
	/// The revision of the session credential it last carried, if it carried one.
	credential: Option<u64>,
	demand: track::Demand,
	/// Nobody subscribing at all (only fetches asked) needs no subscription.
	subscribed: bool,
	done: ReadPublishDone,
}

impl SubscribeOnce {
	fn new(
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		target: Target,
		gate: &crate::auth::Gate,
	) -> Self {
		let plan = Plan::new(&target, this.version, this.state.lock().refuses_ranges);
		let key = (broadcast_path.clone(), track_name.into());
		// A listed track's paused subscription is already this track's upstream copy, so
		// resume it rather than open a second one.
		let step = match this.want(&key) {
			Some(handoff) => OnceStep::Adopt { target, handoff },
			None => OnceStep::Open {
				target,
				open: Default::default(),
			},
		};
		Self {
			source: None,
			key,
			gate: gate.unnamed(),
			_working: this.session.work().start(),
			validity: this.validity.start(),
			plan,
			step,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
	) -> Poll<Option<Idle>> {
		loop {
			let flow = match std::mem::replace(&mut self.step, OnceStep::Done) {
				OnceStep::Adopt { target, handoff } => {
					self.adopt(waiter, this, broadcast_path, track_name, group_fetches, target, handoff)
				}
				OnceStep::Replace { target, mut cancelling } => {
					let _ = group_fetches.poll(waiter);
					match cancelling.poll(waiter) {
						Poll::Ready(()) => Flow::Next(OnceStep::Open {
							target,
							open: Default::default(),
						}),
						Poll::Pending => Flow::Wait(OnceStep::Replace { target, cancelling }),
					}
				}
				OnceStep::Open { target, open } => {
					self.open(waiter, this, broadcast_path, track_name, group_fetches, target, open)
				}
				OnceStep::Write { target, req, held } => {
					self.write(this, broadcast_path, track_name, target, req, held)
				}
				OnceStep::Answer(answering) => {
					self.answer(waiter, this, broadcast_path, track_name, group_fetches, answering)
				}
				OnceStep::Abandon {
					mut cancelling,
					resumed,
				} => match cancelling.poll(waiter) {
					// A resumed copy goes back to lingering, unless the session took it.
					Poll::Ready(_) => Flow::Ready(resumed),
					Poll::Pending => {
						let _ = group_fetches.poll(waiter);
						Flow::Wait(OnceStep::Abandon { cancelling, resumed })
					}
				},
				OnceStep::Refuse(mut cancelling) => match cancelling.poll(waiter) {
					Poll::Ready(_) => Flow::Ready(None),
					Poll::Pending => Flow::Wait(OnceStep::Refuse(cancelling)),
				},
				OnceStep::Serve(mut serving) => {
					if let Some(shared) = &mut serving.live.shared {
						shared.poll(waiter);
					}
					match self.poll_end(waiter, this, group_fetches, &mut serving) {
						Poll::Ready(end) => {
							match self.ended(this, broadcast_path, track_name, group_fetches, &mut serving, end) {
								Served::Continue => Flow::Next(OnceStep::Serve(serving)),
								Served::Ended(ending) => self.finish(this, serving, ending),
								Served::Settle {
									settle,
									fill,
									count,
									end,
								} => Flow::Next(OnceStep::Settle {
									serving,
									settle,
									fill,
									count,
									end,
								}),
							}
						}
						Poll::Pending => Flow::Wait(OnceStep::Serve(serving)),
					}
				}
				OnceStep::Settle {
					mut serving,
					mut settle,
					fill,
					count,
					end,
				} => {
					serving.live.poll_joining(waiter);
					// Cache misses keep going meanwhile, such as one the fill settling just
					// released to FETCH the joined group.
					let _ = group_fetches.poll(waiter);
					match poll_settled(&mut settle, waiter, &fill, count) {
						Poll::Ready(()) => self.settled(this, serving, fill, end),
						Poll::Pending => Flow::Wait(OnceStep::Settle {
							serving,
							settle,
							fill,
							count,
							end,
						}),
					}
				}
				OnceStep::Datagrams { serving, routed } => {
					let _ = group_fetches.poll(waiter);
					match routed.poll_closed(waiter) {
						Poll::Ready(_) => self.finish(this, serving, Ending::Closed(Ok(()))),
						Poll::Pending => Flow::Wait(OnceStep::Datagrams { serving, routed }),
					}
				}
				OnceStep::Cancel { mut cancelling, live } => {
					let _ = group_fetches.poll(waiter);
					match cancelling.poll(waiter) {
						Poll::Ready(_) => Flow::Ready(live.map(|live| live.idle(false))),
						Poll::Pending => Flow::Wait(OnceStep::Cancel { cancelling, live }),
					}
				}
				OnceStep::Done => Flow::Ready(None),
			};
			match flow {
				Flow::Next(step) => self.step = step,
				Flow::Wait(step) => {
					self.step = step;
					return Poll::Pending;
				}
				Flow::Ready(idle) => return Poll::Ready(idle),
			}
		}
	}

	/// Wait for a listed track's paused subscription to be handed over, and resume it.
	#[expect(clippy::too_many_arguments, reason = "one step state uses each input directly")]
	fn adopt(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		mut target: Target,
		handoff: kio::Shared<tracks::Handoff>,
	) -> Flow {
		// The handoff waits for the held stream to flush, which a peer withholding credit can
		// stall, so nobody wanting the track any more ends the wait too. Every wait here drives
		// the fetches a lingering copy started.
		let _ = group_fetches.poll(waiter);
		let adopt = if self.gate.poll_denied(waiter).is_ready() {
			Err(Abandon::Failed(Error::Stream(crate::StreamError::Unauthorized)))
		} else if let Err(err) = self.validity.check(waiter) {
			Err(Abandon::Failed(err))
		} else if let Poll::Ready(adopted) = Subscriber::poll_handoff(&handoff, waiter) {
			Ok(adopted)
		} else {
			let unwanted = match &mut target {
				Target::Request(request) => crate::util::poll_unwanted(&mut request.demand(), waiter),
				Target::Resume(idle) => crate::util::poll_unwanted(&mut idle.demand, waiter),
			};
			if unwanted.is_pending() {
				return Flow::Wait(OnceStep::Adopt { target, handoff });
			}
			Err(Abandon::Unused)
		};
		match adopt {
			Ok(Some(upstream)) if this.state.lock().refuses_ranges => {
				this.remove_subscribe(upstream.request_id);
				this.entry_ended(
					&self.key,
					upstream.request_id,
					Err(Error::Stream(crate::StreamError::Cancel)),
				);
				Flow::Next(OnceStep::Replace {
					target,
					cancelling: Subscriber::cancelling(upstream.stream),
				})
			}
			Ok(Some(upstream)) => {
				this.adopted(&self.key, upstream.request_id);
				let tracks::Upstream {
					token_grant,
					credential,
					stream,
					messages,
					request_id,
					alias,
					properties,
					owed,
					// This subscription forwards into the copy itself from here.
					copy: _,
				} = upstream;
				if let Some(token) = &token_grant {
					self.gate.bind(token.clone());
				}
				let fill = self.register(this, broadcast_path, track_name, &target, request_id, true);
				Flow::Next(OnceStep::Write {
					target,
					req: OnceRequest {
						id: request_id,
						stream,
						messages,
						fill,
						token_grant,
					},
					held: Some(tracks::Resumed {
						alias,
						properties,
						owed,
						credential,
						ended: None,
					}),
				})
			}
			Ok(None) => Flow::Next(OnceStep::Open {
				target,
				open: Default::default(),
			}),
			Err(Abandon::Failed(err)) => {
				this.unwant(self.key.clone(), &handoff);
				target.fail(err);
				Flow::Ready(None)
			}
			// Nobody wants the track: a resumed copy lingers again, a request is refused.
			Err(Abandon::Unused) => match target {
				Target::Resume(idle) => {
					this.unwant(self.key.clone(), &handoff);
					Flow::Ready(Some(idle))
				}
				Target::Request(request) if request.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => {
					this.unwant(self.key.clone(), &handoff);
					Flow::Ready(None)
				}
				target => Flow::Next(OnceStep::Adopt { target, handoff }),
			},
		}
	}

	/// Open a fresh request stream and register the request under its ID.
	#[expect(clippy::too_many_arguments, reason = "one step state uses each input directly")]
	fn open(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		target: Target,
		mut open: crate::transport::open::Open,
	) -> Flow {
		let _ = group_fetches.poll(waiter);
		let opened = if self.gate.poll_denied(waiter).is_ready() {
			Err(Error::Stream(crate::StreamError::Unauthorized))
		} else if let Err(err) = self.validity.check(waiter) {
			Err(err)
		} else {
			match Stream::poll_open(&this.session, &mut open, this.version, waiter) {
				Poll::Ready(opened) => opened,
				Poll::Pending => return Flow::Wait(OnceStep::Open { target, open }),
			}
		};
		let stream = match opened {
			Ok(stream) => stream.with_stats(this.origin.stats()),
			Err(err) => {
				target.fail(err);
				return Flow::Ready(None);
			}
		};
		let id = this.control.next_request_id();
		let messages = super::request_stream::Messages::new(this.session.clone());
		let fill = self.register(this, broadcast_path, track_name, &target, id, false);
		Flow::Next(OnceStep::Write {
			target,
			req: OnceRequest {
				id,
				stream,
				messages,
				fill,
				token_grant: None,
			},
			held: None,
		})
	}

	/// Register the request before writing SUBSCRIBE so SUBSCRIBE_OK can bind its alias,
	/// and so a fill fetch stream that overtakes it finds the subscription it answers.
	/// `held` when it resumes a held subscription. Returns the fill registered for it.
	fn register(
		&self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		target: &Target,
		request_id: RequestId,
		held: bool,
	) -> kio::Producer<Fill> {
		let fill = kio::Producer::new(match self.plan.join.fill.is_some() || self.plan.join.fetch {
			true => Fill::Requested,
			false => Fill::Done,
		});
		let mut state = this.state.lock();
		forget_retired_track(&state.aliases, broadcast_path, track_name);
		// A resumed subscription keeps the alias it is bound to and the data streams it
		// counted while it forwarded before.
		let (alias, tail) = match held {
			true => state
				.subscribes
				.remove(&request_id)
				.map(|held| (held.alias, held.tail))
				.unwrap_or_default(),
			false => Default::default(),
		};
		state.subscribes.insert(
			request_id,
			TrackState {
				// A resumed copy is the session's to abort from here on.
				producer: target.producer().cloned(),
				alias,
				tail,
				..TrackState::pending(track_name.to_owned(), broadcast_path.clone(), fill.clone())
			},
		);
		fill
	}

	/// Write the SUBSCRIBE, or the update resuming a held subscription, and park the origin
	/// request where a session abort can reject it.
	fn write(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		target: Target,
		mut req: OnceRequest,
		held: Option<tracks::Resumed>,
	) -> Flow {
		// The aggregate is read now: a subscriber can join while the request ID and stream
		// were awaited. Updates follow its priority from here, but no draft lets one change
		// the order.
		let aggregate = target.subscription();
		// A resumed subscription keeps the credential it was opened with.
		let (token, credential) = match &held {
			Some(held) => (None, held.credential),
			None => this.credential(),
		};
		let sent = Sent {
			credential,
			priority: aggregate.as_ref().map(|s| s.policy().priority).unwrap_or(0),
			// Without an Established subscription, a relay includes the request it holds.
			new_group: target.new_group(),
			// A timed copy asks for the units its Group IDs are in.
			properties_wanted: match &target {
				Target::Request(_) => true,
				Target::Resume(idle) => idle.properties.timescale.is_some(),
			},
		};
		let order = aggregate.map(|s| s.policy().order).unwrap_or_default();
		let request_id = req.id;
		let join = &self.plan.join;
		// Buffered only: the wait for the answer flushes it, so the local terminals still end
		// a request the peer's send window holds back.
		let written = match &held {
			// Resume the held subscription: its group order is the one it was made with,
			// since no update can change it. Its groups wait on the answer from here.
			Some(held) => {
				this.rebind_alias(request_id, Alias::Resuming(request_id));
				let forward = tracks::Forward {
					forward: true,
					filter: Some(join.filter),
					fill: join.fill,
					priority: Some(sent.priority),
					// Only a track declaring DYNAMIC_GROUPS takes one on an update.
					new_group: sent.new_group.filter(|_| held.properties.dynamic_groups),
					token: None,
				};
				this.buffer_forward(&mut req.stream.writer, &forward)
			}
			None => req.stream.writer.buffer_message(
				ietf::Subscribe::ID,
				&ietf::Subscribe {
					new_group: sent.new_group,
					request_id,
					track_namespace: broadcast_path.clone(),
					track_name: track_name.into(),
					subscriber_priority: super::priority::to_wire(sent.priority),
					group_order: order.into(),
					filter: join.filter,
					fill: join.fill,
					properties_wanted: sent.properties_wanted,
					forward: true,
					rendezvous: false,
					range_filters: false,
					authorization_token: token,
				},
			),
		};
		if let Err(err) = written {
			tracing::debug!(%err, "failed to encode subscribe");
			this.remove_subscribe(request_id);
			this.entry_ended(&self.key, request_id, Err(err.clone()));
			target.fail(err);
			return Flow::Ready(None);
		}

		tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscribe started");

		// Park the origin request where a session abort can reject it. The producer
		// does not exist until SUBSCRIBE_OK, and dropping this task would otherwise
		// end the track as `Dropped`.
		let resumed = match target {
			Target::Request(request) => {
				let mut state = this.state.lock();
				let Some(held) = state.subscribes.get_mut(&request_id) else {
					request.reject(Error::Stream(crate::StreamError::Cancel));
					return Flow::Ready(None);
				};
				held.pending = Some(request);
				None
			}
			Target::Resume(idle) => Some(idle),
		};
		Flow::Next(OnceStep::Answer(Answering {
			req,
			held,
			resumed,
			sent,
		}))
	}

	/// Wait for the answer, or for a local terminal to abandon the request first.
	fn answer(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		mut answering: Answering,
	) -> Flow {
		let _ = group_fetches.poll(waiter);
		let Answering { req, held, resumed, .. } = &mut answering;
		// The SUBSCRIBE goes out without waiting on the peer's SETUP, but its answer is read
		// against whether that SETUP negotiated compressed properties.
		let flate = this.peer_setup.poll_get(waiter).map(|peer| peer.flate);
		let response = match (req.stream.writer.poll_flush(waiter), flate) {
			(Poll::Ready(Err(err)), _) => Poll::Ready(Err(err)),
			(Poll::Ready(Ok(())), Poll::Ready(_)) => {
				this.poll_read_answer(waiter, &mut req.stream, &mut req.messages, held.as_mut())
			}
			_ => Poll::Pending,
		};
		// A local terminal ended the wait for the answer, so the peer still holds the request
		// to cancel.
		let mut unanswered = false;
		let waited = if let Poll::Ready(Err(err)) = response {
			Poll::Ready(AnswerWait::Response(Err(err)))
		} else if let Err(err) = self.validity.check(waiter) {
			unanswered = true;
			Poll::Ready(AnswerWait::Response(Err(err)))
		} else if self.gate.poll_denied(waiter).is_ready() {
			unanswered = true;
			Poll::Ready(AnswerWait::Response(Err(Error::Stream(
				crate::StreamError::Unauthorized,
			))))
		} else if let Poll::Ready(res) = response {
			// An answer that has already arrived wins over the local terminals. Both can be
			// ready in one poll, and taking abandonment there would discard a response the
			// publisher has already sent: if it was a rejection, the request is gone and
			// cancelling it names a dead id back at a peer entitled to object.
			Poll::Ready(AnswerWait::Response(res))
		} else {
			let mut state = this.state.lock();
			match resumed {
				// A session abort drained the subscription, and the copy with it.
				Some(_) if !state.subscribes.contains_key(&req.id) => Poll::Ready(AnswerWait::Gone),
				Some(idle) => crate::util::poll_unwanted(&mut idle.demand, waiter).map(|()| AnswerWait::Unused),
				None => match state.subscribes.get_mut(&req.id).and_then(|held| held.pending.as_mut()) {
					None => Poll::Ready(AnswerWait::Gone),
					Some(pending) => {
						crate::util::poll_unwanted(&mut pending.demand(), waiter).map(|()| AnswerWait::Unused)
					}
				},
			}
		};
		let Poll::Ready(waited) = waited else {
			return Flow::Wait(OnceStep::Answer(answering));
		};

		// A request to abandon: a resumed copy nobody holds any more goes back to lingering,
		// and a request goes once refusing it sticks.
		let abandoned = match waited {
			AnswerWait::Response(res) => {
				// An answer read means the SETUP arrived; only one read decodes compressed properties.
				let flate = flate == Poll::Ready(true);
				return self.accept(this, broadcast_path, track_name, answering, unanswered, res, flate);
			}
			AnswerWait::Gone => true,
			AnswerWait::Unused if answering.resumed.is_some() => true,
			AnswerWait::Unused => {
				let mut state = this.state.lock();
				let request_id = answering.req.id;
				match state
					.subscribes
					.get_mut(&request_id)
					.and_then(|held| held.pending.take())
				{
					None => true,
					Some(pending) if pending.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => true,
					Some(pending) => {
						if let Some(held) = state.subscribes.get_mut(&request_id) {
							held.pending = Some(pending);
						}
						false
					}
				}
			}
		};
		match abandoned {
			true => self.abandon(this, broadcast_path, track_name, answering),
			// Demand returned in the gap.
			false => Flow::Next(OnceStep::Answer(answering)),
		}
	}

	/// Walk away from a request abandoned before it was answered.
	fn abandon(&mut self, this: &Subscriber, broadcast_path: &Path, track_name: &str, answering: Answering) -> Flow {
		tracing::debug!(
			broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path),
			track = %track_name,
			"subscribe abandoned before it was accepted"
		);
		let Answering {
			req,
			held,
			resumed,
			sent,
			..
		} = answering;
		// A held subscription is still the track's entry: pause it again, owing the
		// answer to the resume as well.
		if let Some(held) = held
			&& this.state.lock().subscribes.contains_key(&req.id)
		{
			let upstream = tracks::Upstream {
				token_grant: req.token_grant,
				credential: sent.credential,
				stream: req.stream,
				messages: req.messages,
				request_id: req.id,
				alias: held.alias,
				properties: held.properties,
				owed: held.owed + 1,
				copy: resumed.as_ref().map(|idle| idle.track.clone()),
			};
			this.pause(self.key.clone(), upstream);
			return Flow::Ready(resumed);
		}
		// The publisher may already be serving before it answers. A session abort
		// already rejected the parked request; dropping what remains is not a second one,
		// and it took the resumed copy too.
		let aborted = this.remove_subscribe(req.id).is_none();
		Flow::Next(OnceStep::Abandon {
			cancelling: Subscriber::cancelling(req.stream),
			resumed: resumed.filter(|_| !aborted),
		})
	}

	/// Take in the answer. SUBSCRIBE_OK commits the model's immutable metadata before the
	/// alias releases any data stream that arrived ahead of this control response.
	/// `unanswered` when a local terminal ended the wait, so the peer still holds the request,
	/// and `flate` when the peer's SETUP negotiated compressed properties.
	#[expect(clippy::too_many_arguments, reason = "one step state uses each input directly")]
	fn accept(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		answering: Answering,
		unanswered: bool,
		response: Result<Answer, Error>,
		flate: bool,
	) -> Flow {
		let Answering {
			req,
			mut held,
			mut resumed,
			sent,
		} = answering;
		let request_id = req.id;
		// Only a refusal carries a Retry Interval, which a relay forwards to its own readers.
		let response = match response {
			Ok(Answer::Accepted(accepted)) => Ok(accepted),
			Ok(Answer::Refused(err, retry)) => Err((err, Some(retry))),
			Err(err) => Err((err, None)),
		};
		let accepted = match response {
			// A track that needs a property we do not understand, or carries more than we
			// could forward, is neither processed nor forwarded: the subscription is
			// cancelled and the subscribers refused.
			Ok(accepted) => match refused(&accepted.properties, this.version, flate).map(Error::from) {
				Some(err) => {
					tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, %err, "subscribe refused");
					// Refuse before waiting on the peer to acknowledge the cancellation.
					if let Some(pending) = this.take_pending(request_id) {
						pending.reject(err.clone());
					}
					this.remove_subscribe(request_id);
					this.entry_ended(&self.key, request_id, Err(err.clone()));
					if let Some(idle) = resumed {
						let _ = idle.track.abort(err);
					}
					return Flow::Next(OnceStep::Refuse(Subscriber::cancelling(req.stream)));
				}
				None => accepted,
			},
			Err((err, retry)) => {
				tracing::debug!(id = %request_id, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, %err, "subscribe response error");
				// Refuse before waiting on the peer to acknowledge the cancellation.
				if let Some(pending) = this.take_pending(request_id) {
					pending.refuse(crate::track::Refusal::new(err.clone(), retry));
				}
				this.remove_subscribe(request_id);
				// A held subscription that the publisher ended before answering ends its
				// entry as the PUBLISH_DONE says; one whose resume failed fails it, and is
				// cancelled since its PUBLISH_DONE has yet to come.
				let ended = held.as_mut().and_then(|held| held.ended.take());
				let cancel = unanswered || (held.is_some() && ended.is_none());
				let finished = matches!(ended, Some(Ok(())));
				this.entry_ended(&self.key, request_id, ended.unwrap_or_else(|| Err(err.clone())));
				// A resumed copy whose track finished before the resume was answered cannot
				// place the end, so it lingers again and its reader's SUBSCRIBE learns it.
				if finished && resumed.is_some() {
					return Flow::Ready(resumed);
				}
				if let Some(idle) = resumed {
					let _ = match retry {
						Some(retry) => idle.track.refuse(err, retry),
						None => idle.track.abort(err),
					};
				}
				return match cancel {
					true => Flow::Next(OnceStep::Refuse(Subscriber::cancelling(req.stream))),
					false => Flow::Ready(None),
				};
			}
		};
		let Accepted {
			alias,
			properties,
			largest,
		} = accepted;
		// A resumed SUBSCRIBE opts out of the properties from draft-22, so its answer carries
		// none and the copy keeps the ones it learned. Before that the answer declares them
		// again. A pause holds these too, so a later resume still knows DYNAMIC_GROUPS.
		let properties = match &resumed {
			Some(idle) if held.is_none() && !sent.properties_wanted && ietf::Filter::is_draft20(this.version) => {
				idle.properties.clone()
			}
			_ => properties,
		};
		let timing = properties.timescale;
		let info = accepted_info(&properties, this.version);
		let resuming = resumed.is_some().then(|| {
			largest.map(|largest| track::Position {
				group: largest.group,
				frame: largest.object,
			})
		});
		let plan = &self.plan;
		// A fresh copy is staged until the answer is written in below, so no reader sees it
		// before its Largest and start.
		let mut staged = None;
		let (mut track, dynamic) = match resumed.take() {
			Some(idle) => {
				if !this.state.lock().subscribes.contains_key(&request_id) {
					// Aborted with the session while the answer was in hand.
					return Flow::Ready(None);
				}
				(idle.track, idle.dynamic)
			}
			None => {
				let Some(request) = this.take_pending(request_id) else {
					// Aborted while the answer was in hand. The parked request is already rejected.
					this.remove_subscribe(request_id);
					return Flow::Ready(None);
				};
				// Pending until the answer is written in below, so a relay serving the copy
				// never reads the requested floor as where the feed starts.
				let request = request.request_start(plan.start);
				// Serves cache misses with a group FETCH. Registered before accepting, so a
				// miss queued meanwhile waits for it rather than failing for want of a handler.
				let dynamic = request.requests();
				let copy = request.stage(info);
				let track = track::Producer::clone(&copy);
				staged = Some(copy);
				(track, dynamic)
			}
		};
		track.received_moq_transport();
		track.anchored();
		track.starts_at_keys();
		// Object IDs can start past zero or skip, while readers see frame ordinals, so only
		// the group carries over: its first frame is the edge a reader can count on.
		if let Some(largest) = largest {
			track.report_object(largest.group, largest.object);
			// A live join's Largest is where its feed is, which a reader's live join measures
			// from even when a newer group lands before the joined one.
			if plan.live {
				track.report_edge(largest.group);
			}
		}
		// A live join starts at the publisher's edge; an absolute one where it asked. With
		// no Largest the join skips nothing, so every group is owed: a lower one's stream
		// may still arrive after a higher one's. This resolves the pending start. A join
		// from the oldest group leaves the groups below the edge fillable, since its readers
		// want the backlog. A join at the live edge leaves them to readers naming them:
		// moq-transport carries no max age to judge them by.
		let _ = match (plan.live, plan.start, largest) {
			(true, Some(0), Some(largest)) => track.start_resolved(largest.group),
			(true, _, Some(largest)) => track.start_at(largest.group),
			(true, _, None) => track.start_at(0),
			(false, start, _) => track.start_at(start),
		};
		let shared = match (this.session.max_datagram_size() > 0, &self.source) {
			(true, Some(source)) => Shared::new(this, source, self.key.clone(), &track),
			_ => None,
		};
		if let Some(staged) = staged {
			// `track`, a clone, keeps the committed track open.
			let _ = staged.commit();
		}
		{
			let mut state = this.state.lock();
			if let Some(held) = state.subscribes.get_mut(&request_id) {
				held.producer = Some(track.clone());
				held.datagram = shared.as_ref().map(|shared| shared.producer.clone());
				held.timing = timing;
				held.fill_ok(largest);
				// A group-0 start joins filterless with no fill for the Largest group's head,
				// so a stream there that starts mid-group is a cut message: drop it, and the
				// readers skip that group, rather than surface its tail as the whole group.
				// Largest's object is inclusive, so even object 0 may already be gone.
				if plan.live
					&& plan.start == Some(0)
					&& let Some(largest) = largest
				{
					held.headless_through = held.headless_through.max(Some(largest.group));
				}
			}
		}
		this.entry_info(&self.key, request_id, track.info());
		// A resumed subscription stays bound to the alias it was held with.
		if held.is_some() {
			this.rebind_alias(request_id, Alias::Active(request_id));
		} else if let Err(err) = this.register_alias(request_id, alias) {
			if matches!(err, Error::Duplicate) {
				tracing::warn!(track_alias = %alias, "publisher reused a live track alias for another track");
				this.session.close(
					super::error::to_session_code(&SessionError::from(&err)),
					err.to_string().as_ref(),
				);
			} else {
				tracing::warn!(track_alias = %alias, %err, "could not bind track alias");
				// Refuse before waiting on the peer to acknowledge the cancellation.
				this.remove_subscribe(request_id);
				this.entry_ended(&self.key, request_id, Err(err.clone()));
				let _ = track.abort(err);
				return Flow::Next(OnceStep::Refuse(Subscriber::cancelling(req.stream)));
			}
			this.remove_subscribe(request_id);
			let _ = track.abort(err);
			return Flow::Ready(None);
		}
		let fetching = match plan.join.fetch && largest.is_some() {
			true => this.start_joining_fetch(request_id, &track),
			false => None,
		};

		let joined = (plan.live && plan.start.is_none()).then(|| largest.map_or(0, |largest| largest.group));
		let sent_bounds = (
			plan.start,
			plan.subscription.as_ref().and_then(|subscription| subscription.end()),
		);
		let live = Established {
			alias,
			properties,
			largest,
			timing,
			shared,
			resuming,
			fetching,
			requested: sent.new_group,
			dynamic_groups: track.info().refresh.enabled(),
			wanted: false,
			sent_priority: sent.priority,
			priority: sent.priority,
			sent_bounds,
			wanted_bounds: sent_bounds,
			joined,
			unanswered: 0,
			updated_range: false,
			credential: sent.credential,
			demand: track.demand(),
			subscribed: track
				.subscription()
				.is_some_and(|subscription| !subscription.ranges.is_empty()),
			done: ReadPublishDone::default(),
			track,
			dynamic,
		};
		Flow::Next(OnceStep::Serve(Serving { req, live }))
	}

	/// The event that ends or updates the Established subscription.
	fn poll_end(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		group_fetches: &mut TaskSet,
		serving: &mut Serving,
	) -> Poll<ServeEnd> {
		let Serving { req, live } = serving;
		let request_id = req.id;
		let fill = &req.fill;
		let stream = &mut req.stream;
		let messages = &mut req.messages;

		if self.gate.poll_denied(waiter).is_ready() {
			return Poll::Ready(ServeEnd::Revoked);
		}
		// An update the peer's send window holds back goes out from here, so it never
		// holds back the ends below.
		if let Poll::Ready(Err(err)) = stream.writer.poll_flush(waiter) {
			return Poll::Ready(ServeEnd::Failed(err));
		}
		live.poll_joining(waiter);
		// The track ending, with an error or not, is for the arms below to report.
		if let Poll::Ready(Ok(Some(requested))) = live.dynamic.poll_requested_fill(waiter) {
			return Poll::Ready(ServeEnd::Fill(requested));
		}
		let _ = group_fetches.poll(waiter);
		let track = &mut live.track;
		// A group past the answer's Largest also makes the copy current, so a join
		// whose head never arrives cannot hold every later group back.
		if let Some(largest) = live.resuming
			&& (poll_headed(fill, waiter).is_ready()
				|| largest.is_some_and(|largest| track.poll_past(largest.group, waiter).is_ready()))
		{
			// An absolute feed starts where it asked, whatever the answer's Largest; a
			// live join's starts there.
			let from = live.sent_bounds.0.filter(|_| !self.plan.live);
			let answered = match largest {
				// A feed ending before the answer's Largest never shows it, so the
				// answer alone makes the copy current. A live join's feed is open.
				Some(largest) if !self.plan.live && live.sent_bounds.1.is_some_and(|end| end <= largest.group) => {
					track.set_live_ahead(Some(largest), None, from)
				}
				// An Object ID is no frame ordinal, so the cache does not record it.
				largest => track.set_live(largest, None, from),
			};
			live.resuming = None;
			// An answer behind the copy's cache fails it.
			if let Err(err) = answered {
				tracing::warn!(%err, "subscribe ok behind the cache");
				return Poll::Ready(ServeEnd::Invalid(err));
			}
		}
		// The last subscriber left: the upstream subscription goes with it, as on
		// lite, and the copy lingers for fetches and a returning subscriber.
		while let Poll::Ready(Ok(subscription)) = live.track.poll_subscription_changed(waiter) {
			live.subscribed = subscription
				.as_ref()
				.is_some_and(|subscription| !subscription.ranges.is_empty());
			if let Some(subscription) = subscription {
				live.priority = subscription.policy().priority;
				live.wanted_bounds = wire_bounds(&subscription, live.joined);
			}
		}
		loop {
			match live.demand.poll_wanted_changed(waiter) {
				Poll::Ready(Ok(next)) => live.wanted = next,
				Poll::Ready(Err(_)) => live.wanted = false,
				Poll::Pending => break,
			}
			if !live.wanted {
				break;
			}
		}
		if !live.subscribed || !live.wanted {
			return Poll::Ready(ServeEnd::Idle);
		}
		let updating = &live.track;
		let done = live.done.poll(
			waiter,
			&mut stream.reader,
			this.version,
			&mut live.unanswered,
			messages,
			|ok| {
				if let Some(largest) = ok.largest {
					updating.report_object(largest.group, largest.object);
				}
				let mut state = this.state.lock();
				if let Some(held) = state.subscribes.get_mut(&request_id) {
					held.fill_ok(ok.largest);
				}
			},
		);
		if let Poll::Ready(res) = done {
			// Only the update was refused, so the copy outlives the subscription it ended.
			let refused = live.updated_range
				&& live.unanswered > 0
				&& (res.as_ref()).is_ok_and(|done| done.status_code == ietf::PublishDoneStatus::UpdateFailed.code());
			if refused {
				this.state.lock().refuses_ranges = true;
				return Poll::Ready(ServeEnd::Reopen);
			}
			let res = res.and_then(|done| done.end(this.version).map(|()| done));
			return Poll::Ready(ServeEnd::Done(res));
		}
		// One REQUEST_UPDATE in flight at a time, which any MAX_REQUEST_UPDATES
		// allows. Changes arriving meanwhile coalesce into the aggregate, read
		// once its answer lands. Polled after the answers are read for that reason.
		if live.unanswered > 0 {
			return Poll::Pending;
		}
		let new_group = live.demand.poll_asked(waiter).filter(|&value| {
			live.dynamic_groups
				&& largest_group(&live.track, live.largest).is_some_and(|largest| value > largest)
				&& live.requested.is_none_or(|requested| value > requested)
		});
		let bounds = live.wanted_bounds;
		let sent_bounds = live.sent_bounds;
		let refuses_ranges = this.state.lock().refuses_ranges;
		if refuses_ranges && !live.covered() {
			return Poll::Ready(ServeEnd::Reopen);
		}
		let widened = match (bounds.0, sent_bounds.0) {
			(None, Some(_)) => true,
			(Some(start), Some(prior)) => start < prior,
			_ => false,
		} || match (bounds.1, sent_bounds.1) {
			(None, Some(_)) => true,
			(Some(end), Some(prior)) => end > prior,
			_ => false,
		};
		// A narrower range a peer refuses to update to only delivers more than it asks.
		let ranges = if bounds != sent_bounds && !refuses_ranges {
			// Widen from the requested group bounds, not a fresh Next Object edge:
			// that would cut the unread tail of a group already in flight.
			let mut join = Join {
				filter: match bounds {
					(None | Some(0), None) => Filter::Unfiltered,
					(start, end) => Filter::Absolute {
						start: ietf::Location {
							group: start.unwrap_or(0),
							object: 0,
						},
						end: end
							.and_then(|end| end.checked_sub(1))
							.map(|group| ietf::EndLocation { group, object: None }),
					},
				},
				..Default::default()
			};
			if widened && Filter::is_draft20(this.version) {
				join.fill = Some(ietf::Fill {
					filter: Some(match bounds.0 {
						None => Filter::Relative(1),
						Some(_) => join.filter,
					}),
					group_order: Some(GroupOrder::Ascending),
					range_filters: false,
				});
			}
			Some(join)
		} else {
			None
		};
		let mut update = Update {
			filter: ranges.as_ref().map(|join| join.filter),
			fill: ranges.and_then(|join| join.fill),
			priority: (live.priority != live.sent_priority).then_some(live.priority),
			new_group,
			token: this.poll_renewal(&mut live.credential, waiter),
		};
		let mut state = this.state.lock();
		let Some(held) = state.subscribes.get_mut(&request_id) else {
			return Poll::Ready(ServeEnd::Idle);
		};
		// Reserve the new fill while holding the old slot. A stream that already
		// owns a head must hand it off, but a reset may have discarded a pending
		// fill's header, leaving nothing that could settle that request.
		let prior_fill = held.fill.clone();
		let filling = if update.fill.is_some() {
			match prior_fill.poll(waiter, |fill| match **fill {
				Fill::Active | Fill::Ready { .. } => Poll::Pending,
				_ => Poll::Ready(()),
			}) {
				Poll::Ready(Ok(fill)) => Some(fill),
				Poll::Ready(Err(_)) => {
					return Poll::Ready(ServeEnd::Invalid(Error::Stream(crate::StreamError::Cancel)));
				}
				Poll::Pending => {
					update.filter = None;
					update.fill = None;
					None
				}
			}
		} else {
			None
		};
		if update.priority.is_none() && update.new_group.is_none() && update.filter.is_none() && update.token.is_none()
		{
			return Poll::Pending;
		}
		let update_id = this.control.next_request_id();
		if let Some(mut filling) = filling {
			// A handler may already have the old header and be waiting on its
			// answer. It must keep the old state, never claim the new request.
			if let Fill::Failed { key } = *filling {
				held.headless_through = held.headless_through.max(Some(key));
			}
			filling.cancel();
			drop(filling);
			held.fill = kio::Producer::new(Fill::Requested);
			held.fill_range = match update.fill.and_then(|fill| fill.filter.or(update.filter)) {
				Some(Filter::Absolute { start, end }) => Some((start, end.map(|end| end.group))),
				Some(Filter::Unfiltered) => Some((ietf::Location { group: 0, object: 0 }, None)),
				_ => None,
			};
			let previous = held.fetch_id.replace(update_id);
			if let Some(previous) = previous {
				state.fetches.remove(&previous);
			}
			state.fetches.insert(update_id, FillRequest::Update(request_id));
		}
		Poll::Ready(ServeEnd::Update(update_id, update, bounds))
	}

	/// Act on an event of the Established subscription.
	fn ended(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		serving: &mut Serving,
		end: ServeEnd,
	) -> Served {
		let Serving { req, live } = serving;
		match end {
			ServeEnd::Invalid(err) => {
				let _ = live.track.clone().abort(err.clone());
				Served::Ended(Ending::Cancelled { err, revoked: false })
			}
			ServeEnd::Update(update_id, update, bounds) => {
				req.messages
					.carrying(&this.auth, update.token.as_ref().and(live.credential));
				let changed_range = update.filter.is_some();
				let (asked, new_group) = (update.priority, update.new_group);
				if let Err(err) = req.stream.writer.buffer_message(
					ietf::SubscribeUpdate::ID,
					&ietf::SubscribeUpdate {
						request_id: update_id,
						subscriber_priority: update.priority.map(super::priority::to_wire),
						forward: None,
						filter: update.filter,
						authorization_token: update.token,
						new_group: update.new_group,
						fill: update.fill,
					},
				) {
					tracing::debug!(%err, "failed to update the subscription");
					let _ = live.track.clone().abort(err.clone());
					return Served::Ended(Ending::Closed(Err(err)));
				}
				if changed_range {
					live.sent_bounds = bounds;
					let _ = live.track.start_at(live.sent_bounds.0);
				}
				if let Some(asked) = asked {
					live.sent_priority = asked;
				}
				if let Some(value) = new_group {
					live.requested = Some(value);
				}
				live.unanswered += 1;
				live.updated_range = changed_range;
				Served::Continue
			}
			ServeEnd::Reopen => {
				tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "peer refuses range updates, subscribing again");
				// The copy lingers, and subscribes again at once for the readers it kept.
				Served::Ended(Ending::Cancelled {
					err: Error::Stream(crate::StreamError::Cancel),
					revoked: false,
				})
			}
			ServeEnd::Failed(err) => {
				tracing::debug!(%err, "failed to update the subscription");
				let _ = live.track.clone().abort(err.clone());
				Served::Ended(Ending::Closed(Err(err)))
			}
			ServeEnd::Revoked => {
				tracing::info!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscription no longer authorized");
				let _ = live
					.track
					.clone()
					.abort(Error::Stream(crate::StreamError::Unauthorized));
				Served::Ended(Ending::Cancelled {
					err: Error::Stream(crate::StreamError::Unauthorized),
					revoked: true,
				})
			}
			ServeEnd::Fill(requested) => {
				group_fetches.push(ServeFill::new(
					this.clone(),
					broadcast_path.clone(),
					track_name.to_owned(),
					requested,
					Later::Known(live.timing),
					Some(Heading { request_id: req.id }),
					None,
				));
				Served::Continue
			}
			ServeEnd::Idle => {
				tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscribe cancelled (idle)");
				Served::Ended(Ending::Idle)
			}
			ServeEnd::Done(res) => {
				// Only TRACK_ENDED ends a listing entry quietly; a clean end of another
				// kind, such as SUBSCRIPTION_ENDED, leaves the track's fate unknown.
				let end = match &res {
					Ok(done) => tracks::listing_end(done, this.version),
					Err(err) => Err(err.clone()),
				};
				match res.map(|done| done.stream_count) {
					Ok(count) => {
						tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscribe complete");
						// The publisher sends PUBLISH_DONE once every data stream it opened
						// is closed, but QUIC does not order them, so some can still be on
						// their way. Wait until Stream Count of their headers arrived and
						// each is read to its end, or a bounded grace for any reset before
						// its header (the draft says to use a timeout). The count is a hint:
						// a published peer sends 0, which waits out the grace.
						let held = this
							.state
							.lock()
							.subscribes
							.get(&req.id)
							.map(|held| (held.tail.consume(), held.fill.clone()));
						match held {
							Some((tail, fill)) => {
								return Served::Settle {
									settle: Settle::new(&this.runtime, tail),
									fill,
									count,
									end,
								};
							}
							None => live.publisher_ended(&end),
						}
					}
					Err(err) => {
						tracing::debug!(%err, "subscribe ended with error");
						let _ = live.track.clone().abort(err);
					}
				}
				// The publisher already ended the request, so there is nothing to cancel.
				Served::Ended(Ending::Closed(end))
			}
		}
	}

	/// The publisher's end, its data streams accounted for, reaches the copy.
	fn settled(
		&mut self,
		this: &Subscriber,
		mut serving: Serving,
		fill: kio::Producer<Fill>,
		end: Result<(), Error>,
	) -> Flow {
		// No tail is coming for the head. Only TRACK_ENDED makes it the whole group, even one
		// that lands after this. Any other end leaves the group open upstream, so the head is
		// cut short rather than passed off as the whole group.
		if let Ok(mut fill) = fill.write() {
			match &end {
				Ok(()) => fill.end(),
				Err(err) => fill.abort(err.clone()),
			}
		}
		serving.live.publisher_ended(&end);
		if end.is_ok() && serving.live.shared.is_some() {
			let mut state = this.state.lock();
			let routed = state.datagram_ends.get_or_insert_with(Default::default).consume();
			return Flow::Next(OnceStep::Datagrams { serving, routed });
		}
		// The publisher already ended the request, so there is nothing to cancel.
		self.finish(this, serving, Ending::Closed(end))
	}

	/// Clean up after the Established subscription ended.
	fn finish(&mut self, this: &Subscriber, serving: Serving, ending: Ending) -> Flow {
		let Serving { req, mut live } = serving;
		let request_id = req.id;
		if let Some(mut shared) = live.shared.take() {
			shared.end(match &ending {
				Ending::Idle => Err(Error::Stream(crate::StreamError::Cancel)),
				Ending::Cancelled { err, .. } => Err(err.clone()),
				Ending::Closed(end) => end.clone(),
			});
		}
		// Release an unallocated join now, or let the session cancel its committed request.
		live.fetching = None;

		match &ending {
			Ending::Idle => {
				if this.is_entry(&self.key, request_id) && this.state.lock().subscribes.contains_key(&request_id) {
					// A listed track's subscription pauses rather than ends, held again as its entry.
					live.track.set_idle();
					let upstream = tracks::Upstream {
						token_grant: req.token_grant,
						credential: live.credential,
						stream: req.stream,
						messages: req.messages,
						request_id,
						alias: live.alias,
						properties: live.properties.clone(),
						owed: live.unanswered,
						copy: Some(live.track.clone()),
					};
					this.pause(self.key.clone(), upstream);
					return Flow::Ready(Some(live.idle(false)));
				}
			}
			Ending::Cancelled { err, .. } => this.entry_ended(&self.key, request_id, Err(err.clone())),
			Ending::Closed(end) => this.entry_ended(&self.key, request_id, end.clone()),
		}

		// Clean up
		let aborted = this.remove_subscribe(request_id).is_none();

		let linger = match ending {
			Ending::Closed(end) => {
				// The publisher already ended the request, so a FIN is all we owe it, unless an
				// update its send window held back would go out truncated behind it.
				let mut stream = req.stream;
				match stream.writer.is_flushed() {
					true => {
						stream.writer.finish().ok();
					}
					false => stream.writer.abort(&Error::Stream(crate::StreamError::Cancel)),
				}
				// A reader may still miss history the publisher holds, such as a group whose
				// fetch was in flight as the track ended, so a finished copy keeps serving fills.
				return Flow::Ready((end.is_ok() && !aborted).then(|| live.idle(true)));
			}
			// A session abort took the copy too, and a revoked grant ended it.
			Ending::Idle => !aborted,
			Ending::Cancelled { revoked, .. } => !aborted && !revoked,
		};
		// What the copy cached goes stale from here. Marked before the cancel, which waits
		// on the publisher: it stops serving as soon as the cancel lands, and a reader
		// returning in between must not take the cache as the live edge.
		if linger {
			live.track.set_idle();
		}
		// Refusing the copy wakes its FETCH jobs too. Keep driving their cancels while this
		// stream waits for its FIN, even if the peer never ACKs it.
		Flow::Next(OnceStep::Cancel {
			cancelling: Subscriber::cancelling(req.stream),
			live: linger.then_some(live),
		})
	}
}

impl Established {
	/// Whether the range upstream was asked for delivers all the readers want.
	fn covered(&self) -> bool {
		let (start, end) = self.wanted_bounds;
		let (sent_start, sent_end) = self.sent_bounds;
		let starts = match (start, sent_start) {
			(None, None) => true,
			// The live edge, which a start at or below it reaches.
			(None, Some(sent)) => sent <= largest_group(&self.track, self.largest).unwrap_or(0),
			(Some(start), None) => self.joined.is_some_and(|joined| start >= joined),
			(Some(start), Some(sent)) => start >= sent,
		};
		starts && sent_end.is_none_or(|sent| end.is_some_and(|end| end <= sent))
	}

	/// Drive the joining FETCH until it is done with.
	fn poll_joining(&mut self, waiter: &kio::Waiter) {
		if let Some(fetching) = self.fetching.as_mut()
			&& let Poll::Ready(res) = fetching.poll(waiter)
		{
			self.fetching = None;
			if let Err(err) = res {
				tracing::debug!(%err, "joining FETCH failed, joining at the next whole group");
			}
		}
	}

	/// The publisher ended the subscription with `end`, its data streams accounted for.
	fn publisher_ended(&mut self, end: &Result<(), Error>) {
		// Only TRACK_ENDED ends the track. Any other status ends just this
		// subscription, so the copy fails rather than declare an end the
		// track may run past: a later reader subscribes afresh to the same
		// name, and its groups continue.
		match end {
			// Once an END_OF_TRACK declared the end at the newest group, this
			// ends the copy's wait for the keys below it that never arrived:
			// every data stream is accounted for, so with sparse starts they
			// never existed.
			Ok(()) => {
				let _ = self.track.finish_shared();
			}
			Err(err) => {
				let _ = self.track.clone().abort(err.clone());
			}
		}
	}

	/// The copy, to linger: `finished` once the publisher ended the track.
	fn idle(self, finished: bool) -> Idle {
		Idle {
			demand: self.track.demand(),
			track: self.track,
			dynamic: self.dynamic,
			properties: self.properties,
			finished,
		}
	}
}

/// Keeps a copy nobody subscribes to, cache and all, for fetches and a subscriber
/// returning soon: `Some` once one does, to subscribe again, `None` once nobody held
/// it through the linger, or the session ended. A finished copy never subscribes again.
///
/// The session holds no upstream subscription for the copy meanwhile, so it marks the
/// copy unfed: a bounded read's holes in the history it reached are misses at once, which the
/// fills answer, and a read of what it never reached subscribes (see [`wants_feed`]). A
/// subscription whose ranges all lie below the Largest Object the publisher reported
/// reads only history, so it is served that way too, as a FETCH would be, rather than
/// subscribing.
struct Linger {
	idle: Option<Idle>,
	/// The copy's entry in the session's registry, so a session abort ends it with its error.
	id: u64,
	linger: crate::clock::Deadline,
	subscribed: bool,
	/// The grant stopped covering the copy: its fetches answer before it goes.
	revoked: bool,
}

/// What ended a wait while lingering.
enum LingerStep {
	Fill(track::FillGroups),
	Subscribe,
	Expired,
	Revoked,
	Closed,
}

impl Linger {
	fn new(this: &Subscriber, idle: Idle) -> Self {
		// Registered so a session abort ends the copy with its error.
		let id = {
			let mut state = this.state.lock();
			state.next_lingering += 1;
			let id = state.next_lingering;
			state.lingering.insert(id, idle.track.clone());
			id
		};
		let linger = crate::clock::Deadline::new(&this.runtime);
		idle.track.set_fed(crate::track::Fed::none());
		let subscribed = idle
			.track
			.subscription()
			.is_some_and(|subscription| wants_feed(&subscription, idle.track.reported_group()));
		Self {
			idle: Some(idle),
			id,
			linger,
			subscribed,
			revoked: false,
		}
	}

	/// Leave the linger, subscribing again when `resume`.
	fn finish(&mut self, this: &Subscriber, resume: bool) -> Poll<Option<Idle>> {
		// The session's abort took it out of the registry already, or this does.
		let registered = this.state.lock().lingering.remove(&self.id).is_some();
		Poll::Ready(self.idle.take().filter(|_| resume && registered))
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Poll<Option<Idle>> {
		loop {
			if self.revoked {
				ready!(this.poll_drain(group_fetches, waiter));
				return self.finish(this, false);
			}
			let idle = self.idle.as_mut().expect("lingering");
			let step = if idle.track.poll_aborted(waiter).is_ready() {
				LingerStep::Closed
			} else if gate.poll_denied(waiter).is_ready() {
				LingerStep::Revoked
			} else if let Poll::Ready(Ok(Some(fill))) = idle.dynamic.poll_requested_fill(waiter) {
				LingerStep::Fill(fill)
			} else {
				let _ = group_fetches.poll(waiter);
				while let Poll::Ready(Ok(subscription)) = idle.track.poll_subscription_changed(waiter) {
					self.subscribed = subscription
						.as_ref()
						.is_some_and(|subscription| wants_feed(subscription, idle.track.reported_group()));
				}
				if self.subscribed && !idle.finished {
					LingerStep::Subscribe
				} else if crate::util::poll_unwanted(&mut idle.demand, waiter).is_ready() {
					// Nobody holds it: let it go after the linger. A reader waiting on a fetch
					// holds it too. A holder returning restarts the countdown when it next leaves.
					if self.linger.deadline().is_none() {
						self.linger.set(this.runtime.now().checked_add(track::IDLE_LINGER));
					}
					ready!(self.linger.poll(waiter));
					LingerStep::Expired
				} else {
					self.linger.set(None);
					return Poll::Pending;
				}
			};

			match step {
				LingerStep::Fill(fill) => {
					group_fetches.push(ServeFill::new(
						this.clone(),
						broadcast_path.clone(),
						track_name.to_owned(),
						fill,
						Later::Known(idle.properties.timescale),
						None,
						None,
					));
				}
				LingerStep::Subscribe => {
					// Marked before the SUBSCRIBE goes out: a hole may arrive live from here.
					idle.track.set_fed(crate::track::Fed::All);
					return self.finish(this, true);
				}
				LingerStep::Expired => {
					let mut idle = self.idle.take().expect("lingering");
					match idle.track.abort_unwanted(Error::Stream(crate::StreamError::Cancel)) {
						Ok(()) => {
							tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track released (idle)");
							this.state.lock().lingering.remove(&self.id);
							return Poll::Ready(None);
						}
						Err(used) => {
							idle.track = used;
							self.idle = Some(idle);
							self.linger.set(None);
						}
					}
				}
				LingerStep::Revoked => {
					tracing::info!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "lingering track no longer authorized");
					let _ = idle
						.track
						.clone()
						.abort(Error::Stream(crate::StreamError::Unauthorized));
					self.revoked = true;
				}
				LingerStep::Closed => return self.finish(this, false),
			}
		}
	}
}

impl Subscriber {
	/// Tell the publisher to stop serving a subscription we are walking away from.
	///
	/// Every path that abandons an Established subscription goes through here, because
	/// staying silent is what leaves the publisher serving a track nobody is reading and
	/// feeding an alias we already retired.
	///
	/// There is no UNSUBSCRIBE message, only the stream itself: a FIN is explicitly not a
	/// cancellation (draft-22 section 6.4.2.2), so section 6.4.2.3's pair applies, an endpoint
	/// that has already FINed its sending direction cancels with STOP_SENDING on the
	/// receiving one.
	fn cancelling(mut stream: Stream<Transport, Version>) -> Cancelling {
		// STOP_SENDING needs no acknowledgement, so it goes first and the wait covers only
		// what we still have to deliver.
		stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));

		// Finishing alone would leave the writer's Drop free to RESET_STREAM, and a stream
		// that has sent its FIN is still retransmitting: the reset would discard what we
		// already wrote. Closing consumes the writer, removing that fallback, and waits for
		// the acknowledgement. A request the peer's send window held back resets instead.
		Cancelling(StreamClose::new(stream))
	}

	/// Send the joining FETCH that follows a draft-18 SUBSCRIBE, and keep reading its
	/// answer until the subscription ends.
	///
	/// It asks for the head of the group SUBSCRIBE_OK names as Largest, and nothing below
	/// it: an earlier start's groups are the copy's fills, one FETCH per run of them. The
	/// subscribe's request id names the FETCH. The data
	/// arrives on its own fetch stream and [`RecvFill`] stitches it. A refusal or a
	/// failed send settles the fill as [`Fill::Failed`], as a failed draft-22 fill does: only
	/// the head's group is lost, and a whole group still stands alone. A malformed answer
	/// closes the session.
	fn start_joining_fetch(&self, subscribe_id: RequestId, track: &track::Producer) -> Option<JoiningTask> {
		let fill = self.state.lock().subscribes.get(&subscribe_id)?.fill.clone();
		let state = kio::Shared::<JoiningState>::default();
		let join = JoinFetch {
			this: self.clone(),
			subscribe_id,
			track: track.clone(),
			fill,
			progress: state.clone(),
			validity: self.validity.start(),
			messages: super::request_stream::Messages::new(self.session.clone()),
			step: JoinStep::Open(Default::default()),
		};
		Some(JoiningTask {
			work: Some(join),
			state,
			tasks: self.tasks.clone(),
		})
	}

	/// Learn a track nobody subscribes to from TRACK_STATUS; see [`TrackStatus`].
	#[cfg(test)]
	async fn track_status(
		&mut self,
		broadcast_path: &Path,
		track_name: &str,
		request: track::Request,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Option<Idle> {
		let mut status = TrackStatus::new(self, request);
		kio::wait(|waiter| status.poll(waiter, self, broadcast_path, track_name, group_fetches, gate)).await
	}

	/// The answer to a TRACK_STATUS: TRACK_STATUS_OK, or the publisher's refusal as the inner
	/// error. The outer error is a reply we could not read as either.
	fn poll_read_track_status_response(
		&self,
		reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<Result<Result<ietf::TrackStatusOk, Error>, Error>> {
		let super::request_stream::Framed(type_id, body) = ready!(messages.poll_message(reader, waiter))?;
		// Each answer fills its body exactly: one with bytes left over is not that answer.
		let code = match type_id {
			id if id == ietf::TrackStatusOk::ID => {
				return Poll::Ready(Ok(Ok(body.message::<ietf::TrackStatusOk>(self.version)?)));
			}
			ietf::RequestError::ID if true => body.message::<ietf::RequestError>(self.version)?.error_code,
			_ => return Poll::Ready(Err(Error::UnexpectedMessage)),
		};
		Poll::Ready(Ok(Err(request::from_code(
			code,
			request::Kind::TrackStatus,
			self.version,
		))))
	}
}

/// Reads the PUBLISH_DONE that ends an Established subscription, and on the way the answers
/// to the REQUEST_UPDATEs counted in `unanswered`. Any other message is unexpected.
///
/// The publisher must send it before its FIN (draft-22 section 6.4.2.2), so a FIN
/// without one is a failed request, not a clean end.
#[derive(Default)]
struct ReadPublishDone {
	/// A refused update is followed by PUBLISH_DONE, which ends the subscription. Its
	/// count stays, so no further update goes out meanwhile, and no answer is owed.
	refused: bool,
}

impl ReadPublishDone {
	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		version: Version,
		unanswered: &mut u64,
		messages: &mut super::request_stream::Messages,
		mut acknowledged: impl FnMut(ietf::RequestOk),
	) -> Poll<Result<ietf::PublishDone<'static>, Error>> {
		loop {
			let super::request_stream::Framed(type_id, body) = ready!(messages.poll_message(reader, waiter))?;
			if type_id == ietf::PublishDone::ID {
				let msg = body.message::<ietf::PublishDone>(version)?.into_owned();
				tracing::debug!(message = ?msg, "received publish done");
				return Poll::Ready(Ok(msg));
			}
			let answer =
				matches!(type_id, ietf::RequestOk::ID | ietf::RequestError::ID) && !self.refused && *unanswered > 0;
			if !answer {
				return Poll::Ready(Err(Error::UnexpectedMessage));
			}
			let mut data = body.decoder(version);
			match type_id {
				ietf::RequestOk::ID => {
					let msg = ietf::RequestOk::decode_msg(&mut data, version)?;
					tracing::debug!(message = ?msg, "subscription update ok");
					acknowledged(msg);
					*unanswered -= 1;
				}
				_ => {
					let msg = ietf::RequestError::decode_msg(&mut data, version)?;
					messages.refused(msg.error_code);
					tracing::debug!(message = ?msg, "subscription update refused");
					self.refused = true;
				}
			}
		}
	}
}

/// A subscription's request stream being cancelled; see [`Subscriber::cancelling`].
struct Cancelling(StreamClose);

impl Cancelling {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.0.poll(waiter)) {
			tracing::debug!(%err, "failed to close the subscribe stream");
		}
		Poll::Ready(())
	}
}

/// A draft-18 joining FETCH; see [`Subscriber::start_joining_fetch`].
struct JoinFetch {
	this: Subscriber,
	subscribe_id: RequestId,
	track: track::Producer,
	/// The subscription's fill, which the head this FETCH brings settles.
	fill: kio::Producer<Fill>,
	progress: kio::Shared<JoiningState>,
	validity: crate::model::broadcast::RequestValidity,
	messages: super::request_stream::Messages,
	step: JoinStep,
}

enum JoinStep {
	/// Opening the request stream.
	Open(crate::transport::open::Open),
	/// Waiting for FETCH_OK, flushing the FETCH meanwhile.
	Answer(Stream<Transport, Version>),
	/// The request stays open while the subscription still needs its fill. From draft 18
	/// it may carry a GOAWAY meanwhile; before that, nothing follows the answer here.
	Listen {
		stream: Stream<Transport, Version>,
		/// The publisher finished its side.
		finished: bool,
	},
	/// Closing the request, then ending with how it went.
	Close(StreamClose, Result<(), Error>),
	/// Over: polled no more.
	Done,
}

impl JoinFetch {
	/// Ready once the subscription cancelled the join.
	fn poll_cancelled(progress: &kio::Shared<JoiningState>, waiter: &kio::Waiter) -> Poll<()> {
		progress
			.poll(waiter, |state| {
				state.cancelled.then_some(()).map_or(Poll::Pending, Poll::Ready)
			})
			.map(drop)
	}

	/// Abandon the request's reads and close it, ending with `res`.
	fn close(mut stream: Stream<Transport, Version>, res: Result<(), Error>) -> JoinStep {
		stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
		JoinStep::Close(StreamClose::new(stream), res)
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_join(waiter));
		// A refusal costs only the head, but a malformed answer is the peer breaking the
		// protocol, which closes the session as it would on any request.
		if let Err(err) = &res
			&& is_protocol_violation(err)
		{
			self.this.session.close(
				super::error::to_session_code(&SessionError::from(err)),
				err.to_string().as_ref(),
			);
		}
		// Release a mid-group tail parked on the head, including one still being written:
		// a request that failed after FETCH_OK cannot be trusted to finish its stream.
		if res.is_err() {
			let largest = self
				.this
				.state
				.lock()
				.subscribes
				.get(&self.subscribe_id)
				.and_then(|track| track.fill_largest);
			if let Ok(mut state) = self.fill.write()
				&& matches!(*state, Fill::Requested | Fill::Serving(_) | Fill::Active)
			{
				*state = Fill::failed(largest);
			}
		}
		Poll::Ready(res)
	}

	/// Open the request stream and write the FETCH, registering its ID.
	fn open(
		&mut self,
		waiter: &kio::Waiter,
		open: &mut crate::transport::open::Open,
	) -> Poll<Result<Stream<Transport, Version>, Error>> {
		// This subscription owns its joining fetch, so wait for stream credit.
		// No ID is spent while opening a stream, so dropping a blocked open
		// cannot leave a gap in the peer's sequential request IDs.
		self.validity.check(waiter)?;
		if let Poll::Ready(err) = self.track.poll_aborted(waiter) {
			return Poll::Ready(Err(err));
		}
		let stream = ready!(Stream::poll_open(&self.this.session, open, self.this.version, waiter))?;
		let mut stream = stream.with_stats(self.this.origin.stats());
		let fetch_id = self.this.control.next_request_id();
		self.progress.lock().committed = true;
		{
			let mut state = self.this.state.lock();
			if let Some(track) = state.subscribes.get_mut(&self.subscribe_id) {
				track.fetch_id = Some(fetch_id);
				state.fetches.insert(fetch_id, FillRequest::Joining(self.subscribe_id));
			}
		}
		// Flushed while waiting for the answer, so a cancellation still ends a request the
		// peer's send window holds back.
		stream.writer.buffer_message(
			ietf::Fetch::ID,
			&ietf::Fetch {
				authorization_token: self.this.credential().0,
				request_id: fetch_id,
				subscriber_priority: super::priority::to_wire(
					self.track.subscription().map(|s| s.policy().priority).unwrap_or(0),
				),
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::RelativeJoining {
					subscriber_request_id: self.subscribe_id,
					group_offset: 0,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
				// Served by the subscription it joins, which named the identity.
			},
		)?;
		Poll::Ready(Ok(stream))
	}

	fn poll_join(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			self.step = match std::mem::replace(&mut self.step, JoinStep::Done) {
				JoinStep::Open(mut open) => match self.open(waiter, &mut open) {
					Poll::Ready(Ok(stream)) => JoinStep::Answer(stream),
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						self.step = JoinStep::Open(open);
						return Poll::Pending;
					}
				},
				JoinStep::Answer(mut stream) => {
					if Self::poll_cancelled(&self.progress, waiter).is_ready() {
						self.step = Self::close(stream, Ok(()));
						continue;
					}
					let answer = match stream.writer.poll_flush(waiter) {
						Poll::Ready(Ok(())) => {
							self.this
								.poll_read_fetch_response(&mut stream.reader, &mut self.messages, waiter)
						}
						Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
						Poll::Pending => Poll::Pending,
					};
					match answer {
						Poll::Ready(Ok(_)) => JoinStep::Listen {
							stream,
							finished: false,
						},
						Poll::Ready(Err(err)) => Self::close(stream, Err(err)),
						Poll::Pending => {
							self.step = JoinStep::Answer(stream);
							return Poll::Pending;
						}
					}
				}
				JoinStep::Listen {
					mut stream,
					mut finished,
				} => {
					if !finished {
						match self.messages.poll_end(&mut stream.reader, waiter) {
							Poll::Ready(Ok(())) => finished = true,
							Poll::Ready(Err(err)) => {
								self.step = Self::close(stream, Err(err));
								continue;
							}
							Poll::Pending => {}
						}
					}
					match Self::poll_cancelled(&self.progress, waiter) {
						Poll::Ready(()) => Self::close(stream, Ok(())),
						Poll::Pending => {
							self.step = JoinStep::Listen { stream, finished };
							return Poll::Pending;
						}
					}
				}
				JoinStep::Close(mut close, res) => match close.poll(waiter) {
					Poll::Ready(_) => return Poll::Ready(res),
					Poll::Pending => {
						self.step = JoinStep::Close(close, res);
						return Poll::Pending;
					}
				},
				JoinStep::Done => return Poll::Ready(Ok(())),
			};
		}
	}
}

/// Learns a track nobody subscribes to from TRACK_STATUS, accepting an idle copy that
/// [`Linger`] serves fetches from and subscribes once someone does. `None` once refused or
/// abandoned.
///
/// Fetches go out meanwhile into `group_fetches`, reading their objects only once the
/// status says the timescale. A FETCH_OK carries the same Track Properties, so a refused
/// status still learns the track from one: many relays answer FETCH but not TRACK_STATUS.
/// Only once every fetch ends unanswered does the refusal fail the request.
struct TrackStatus {
	timing: crate::util::Learning<Option<Timescale>>,
	step: StatusStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
enum StatusStep {
	Learn(LearnTrackStatus),
	/// The fetches sent alongside fail with the status: letting them answer first.
	Drain,
}

impl TrackStatus {
	fn new(this: &Subscriber, request: track::Request) -> Self {
		let timing = crate::util::Learning::new();
		Self {
			step: StatusStep::Learn(LearnTrackStatus::new(this, request, timing.later())),
			timing,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Poll<Option<Idle>> {
		loop {
			match &mut self.step {
				StatusStep::Learn(learn) => {
					match ready!(learn.poll(waiter, this, broadcast_path, track_name, group_fetches, gate)) {
						Ok(idle) => {
							self.timing.resolve(Ok(idle.properties.timescale));
							return Poll::Ready(Some(idle));
						}
						Err(err) => {
							self.timing.resolve(Err(err));
							self.step = StatusStep::Drain;
						}
					}
				}
				StatusStep::Drain => {
					ready!(this.poll_drain(group_fetches, waiter));
					return Poll::Ready(None);
				}
			}
		}
	}
}

/// [`TrackStatus`]'s exchange, failing with why the request was refused or abandoned.
struct LearnTrackStatus {
	validity: crate::model::broadcast::RequestValidity,
	/// The object timing the fetches sent alongside read their objects in.
	timing: Later<Option<Timescale>>,
	/// What the first FETCH_OK the fetches sent alongside get says of the track (its
	/// properties, and draft-23's Largest Object), which a refused status learns it from instead.
	fetched: crate::util::Learning<ietf::TrackStatusOk>,
	messages: super::request_stream::Messages,
	step: LearnStep,
}

/// The track being learned, until the answer accepts or refuses it.
struct Asked {
	request: track::Request,
	/// Registered before accepting: `accept` releases the request's own fetch gate, and a
	/// cache-miss fetch queued in the gap would be drained as NotFound.
	dynamic: track::Requests,
}

impl Asked {
	/// Refuse the request with `err`, and fail with it.
	fn reject(self, err: Error) -> Poll<Result<Idle, Error>> {
		self.request.reject(err.clone());
		Poll::Ready(Err(err))
	}
}
enum LearnStep {
	/// Opening the request stream.
	Open {
		asked: Asked,
		open: crate::transport::open::Open,
	},
	/// Waiting for the answer, flushing the TRACK_STATUS meanwhile.
	Response {
		asked: Asked,
		stream: Stream<Transport, Version>,
		demand: track::Demand,
	},
	/// A local terminal ended the wait: closing the request, then failing with it.
	Cancelled(StreamClose, Error),
	/// Checking the answer against what the peer's SETUP negotiated, with the request
	/// stream finished.
	Answered {
		asked: Asked,
		stream: Stream<Transport, Version>,
		/// The peer's answer, its refusal the inner error; the outer one a reply we could not read.
		response: Result<Result<ietf::TrackStatusOk, Error>, Error>,
	},
	/// The status was refused with `err`: waiting for a fetch sent alongside to learn the
	/// track from its FETCH_OK, failing with `err` once none is left to.
	Fetching {
		asked: Asked,
		err: Error,
		fetched: Later<ietf::TrackStatusOk>,
	},
	/// Over: polled no more.
	Done,
}

impl LearnTrackStatus {
	fn new(this: &Subscriber, request: track::Request, timing: Later<Option<Timescale>>) -> Self {
		Self {
			validity: this.validity.start(),
			timing,
			fetched: crate::util::Learning::new(),
			messages: super::request_stream::Messages::new(this.session.clone()),
			step: LearnStep::Open {
				asked: Asked {
					dynamic: request.requests(),
					request,
				},
				open: Default::default(),
			},
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Poll<Result<Idle, Error>> {
		loop {
			self.step = match std::mem::replace(&mut self.step, LearnStep::Done) {
				LearnStep::Open { asked, mut open } => {
					let opened = if gate.poll_denied(waiter).is_ready() {
						Err(Error::Stream(crate::StreamError::Unauthorized))
					} else if let Err(err) = self.validity.check(waiter) {
						Err(err)
					} else {
						match Stream::poll_open(&this.session, &mut open, this.version, waiter) {
							Poll::Ready(opened) => opened,
							Poll::Pending => {
								self.step = LearnStep::Open { asked, open };
								return Poll::Pending;
							}
						}
					};
					let mut stream = match opened {
						Ok(stream) => stream.with_stats(this.origin.stats()),
						Err(err) => return asked.reject(err),
					};
					let request_id = this.control.next_request_id();

					// Flushed while waiting for the answer, so the terminals below still end a
					// request the peer's send window holds back.
					let written = stream.writer.buffer_message(
						ietf::TrackStatus::ID,
						&ietf::TrackStatus {
							authorization_token: this.credential().0,
							request_id,
							track_namespace: broadcast_path.clone(),
							track_name: track_name.into(),
							properties_wanted: true,
						},
					);
					if let Err(err) = written {
						return asked.reject(err);
					}
					LearnStep::Response {
						demand: asked.request.demand(),
						asked,
						stream,
					}
				}
				LearnStep::Response {
					asked,
					mut stream,
					mut demand,
				} => {
					let response = match stream.writer.poll_flush(waiter) {
						Poll::Ready(Ok(())) => {
							this.poll_read_track_status_response(&mut stream.reader, &mut self.messages, waiter)
						}
						Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
						Poll::Pending => Poll::Pending,
					};
					// Nobody wanting the track any more ends the wait on a peer that may never
					// answer, and the session ending fails it with the session's reason.
					let res = if let Poll::Ready(Err(err)) = response {
						Some(SetupResponse::Response(Err(err)))
					} else if let Err(err) = self.validity.check(waiter) {
						Some(SetupResponse::Cancelled(err))
					} else if gate.poll_denied(waiter).is_ready() {
						Some(SetupResponse::Cancelled(Error::Stream(
							crate::StreamError::Unauthorized,
						)))
					} else if let Poll::Ready(res) = response {
						Some(SetupResponse::Response(res))
					} else if let Poll::Ready(err) = this.session.poll_closed(waiter) {
						Some(SetupResponse::Cancelled(this.version.transport_error(err)))
					} else {
						// A fetch needs nothing from the status to go out, only to read its objects.
						self.queue_fills(&asked, this, broadcast_path, track_name, group_fetches, waiter);
						let _ = group_fetches.poll(waiter);
						if crate::util::poll_unwanted(&mut demand, waiter).is_pending() {
							self.step = LearnStep::Response { asked, stream, demand };
							return Poll::Pending;
						}
						None
					};
					match res {
						Some(SetupResponse::Response(response)) => {
							let _ = stream.writer.finish();
							LearnStep::Answered {
								asked,
								stream,
								response,
							}
						}
						Some(SetupResponse::Cancelled(err)) => {
							asked.request.reject(err.clone());
							stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
							LearnStep::Cancelled(StreamClose::new(stream), err)
						}
						None if asked.request.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => {
							stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
							stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
							return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)));
						}
						// Demand returned in the gap.
						None => LearnStep::Response { asked, stream, demand },
					}
				}
				LearnStep::Cancelled(mut close, err) => match close.poll(waiter) {
					Poll::Ready(_) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						self.step = LearnStep::Cancelled(close, err);
						return Poll::Pending;
					}
				},
				LearnStep::Answered {
					asked,
					stream,
					response,
				} => {
					// A track that needs a property we do not understand is not forwarded.
					let flate = match &response {
						Ok(Ok(_)) => match this.peer_setup.poll_get(waiter) {
							Poll::Ready(peer) => peer.flate,
							Poll::Pending => {
								self.step = LearnStep::Answered {
									asked,
									stream,
									response,
								};
								return Poll::Pending;
							}
						},
						_ => false,
					};
					let ok = match response {
						Ok(Ok(ok)) => ok,
						// Only the peer's own refusal can be answered by a FETCH_OK instead.
						Err(err) => {
							tracing::debug!(%err, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status failed");
							drop(stream);
							return asked.reject(err);
						}
						Ok(Err(err)) => {
							tracing::debug!(%err, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status refused");
							drop(stream);
							self.step = LearnStep::Fetching {
								asked,
								err,
								fetched: self.fetched.later(),
							};
							continue;
						}
					};
					drop(stream);
					// The peer answered: a track it describes with a property we do not
					// understand stays refused, whatever a FETCH_OK might leave out.
					if let Some(err) = refused(&ok.properties, this.version, flate).map(Error::from) {
						tracing::debug!(%err, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status refused");
						return asked.reject(err);
					}
					tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status known");
					return Poll::Ready(Ok(Self::accept(this, asked, ok)));
				}
				LearnStep::Fetching { asked, err, fetched } => {
					// A revoked grant or an ended request fails at once, as while the status
					// was pending, and the fetches cancel with it.
					if gate.poll_denied(waiter).is_ready() {
						return asked.reject(Error::Stream(crate::StreamError::Unauthorized));
					}
					if let Err(err) = self.validity.check(waiter) {
						return asked.reject(err);
					}
					self.queue_fills(&asked, this, broadcast_path, track_name, group_fetches, waiter);
					// Drained first: the fetches run here, so one answering as it ends still
					// wins below.
					let drained = this.poll_drain(group_fetches, waiter).is_ready();
					match fetched.poll(waiter) {
						Poll::Ready(Ok(ok)) => {
							// Refused, as above, when it needs a property we do not understand.
							let flate = match this.peer_setup.poll_get(waiter) {
								Poll::Ready(peer) => peer.flate,
								Poll::Pending => {
									self.step = LearnStep::Fetching { asked, err, fetched };
									return Poll::Pending;
								}
							};
							if let Some(err) = refused(&ok.properties, this.version, flate).map(Error::from) {
								return asked.reject(err);
							}
							tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track known from FETCH_OK");
							return Poll::Ready(Ok(Self::accept(this, asked, ok)));
						}
						_ if !drained => {
							self.step = LearnStep::Fetching { asked, err, fetched };
							return Poll::Pending;
						}
						// Every fetch ended without a FETCH_OK, or the session did. The session is
						// read last, so its ending fails it with the session's reason, as while the
						// status was pending, not the refusal.
						_ => match this.session.poll_closed(waiter) {
							Poll::Ready(closed) => return asked.reject(this.version.transport_error(closed)),
							Poll::Pending => return asked.reject(err),
						},
					}
				}
				LearnStep::Done => return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			};
		}
	}

	/// Send a fetch for each fill a reader asks for meanwhile: a fetch needs nothing from the
	/// track's answer to go out, only to read its objects.
	fn queue_fills(
		&self,
		asked: &Asked,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		waiter: &kio::Waiter,
	) {
		while let Poll::Ready(Ok(Some(fill))) = asked.dynamic.poll_requested_fill(waiter) {
			group_fetches.push(ServeFill::new(
				this.clone(),
				broadcast_path.clone(),
				track_name.to_owned(),
				fill,
				self.timing.clone(),
				None,
				Some(self.fetched.clone()),
			));
		}
	}

	/// Accept the idle copy the answer describes.
	fn accept(this: &Subscriber, asked: Asked, ok: ietf::TrackStatusOk) -> Idle {
		let Asked { request, dynamic } = asked;
		// Nothing feeds this copy live: what it caches is fetched, never the live edge.
		// Idle from the accept, so no reader takes it as live in between.
		let track = request.idle().stage(accepted_info(&ok.properties, this.version));
		// Marked received before any reader sees it, so none resolves an anchor this
		// wire dropped.
		track.received_moq_transport();
		track.anchored();
		track.starts_at_keys();
		if let Some(largest) = ok.largest {
			track.report_object(largest.group, largest.object);
		}
		let track = track.commit();
		Idle {
			demand: track.demand(),
			track,
			dynamic,
			properties: ok.properties,
			finished: false,
		}
	}
}

impl Subscriber {
	/// Receive one subgroup stream into its subscription's track; see [`RecvGroup`].
	#[cfg(test)]
	pub async fn recv_group(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Result<(), Error> {
		let mut recv = RecvGroup::new();
		kio::wait(|waiter| recv.poll(waiter, self, stream)).await
	}

	/// Release clean ends after the driver read the transport's datagram queue empty.
	pub(super) fn datagrams_routed(&self) {
		let _ = self.state.lock().datagram_ends.take();
	}

	/// Route OBJECT_DATAGRAM to the shared subscription's datagram model half.
	///
	/// Return an unknown alias so the driver can try after decoding the answers received with it.
	/// A malformed datagram is still a protocol error.
	pub fn recv_datagram(&self, payload: bytes::Bytes) -> Result<Option<u64>, Error> {
		let (datagram, _) = ietf::ObjectDatagram::decode_slice(&payload, self.version)?;
		if let ietf::DatagramBody::Status(status) = &datagram.body
			&& !super::object::status_defined(*status)
		{
			return Err(Error::Session(SessionError::ProtocolViolation));
		}

		let (mut producer, timing) = {
			let state = self.state.lock();
			let aliases = state.aliases.read();
			let Some(request_id) = aliases.map.get(&datagram.track_alias).and_then(|alias| alias.holder()) else {
				return Ok(Some(datagram.track_alias));
			};
			let Some(track) = state.subscribes.get(&request_id) else {
				return Ok(None);
			};
			match &track.datagram {
				Some(producer) => (producer.clone(), track.timing),
				None => {
					tracing::debug!(
						alias = datagram.track_alias,
						group = datagram.group_id,
						"dropping a datagram on a stream track's subscription"
					);
					return Ok(None);
				}
			}
		};

		// A defined status names no payload, and it does not end the datagram track.
		// PUBLISH_DONE is that end.
		let ietf::DatagramBody::Payload(payload) = datagram.body else {
			tracing::debug!(
				alias = datagram.track_alias,
				group = datagram.group_id,
				"dropping a datagram status"
			);
			return Ok(None);
		};
		let object_id = datagram.object_id.unwrap_or(0);
		if object_id != 0 {
			tracing::debug!(
				alias = datagram.track_alias,
				group = datagram.group_id,
				object_id,
				"dropping a datagram with a nonzero object id"
			);
			return Ok(None);
		}

		let tie = match &datagram.properties {
			Some(raw) => match super::object::read(&bytes::Bytes::copy_from_slice(raw), self.version) {
				Ok(decoded) if decoded.group_fin => return Ok(None),
				Ok(decoded) => decoded.tie.unwrap_or(0),
				Err(err) => {
					tracing::debug!(%err, "dropping a datagram with unreadable object properties");
					return Ok(None);
				}
			},
			None => 0,
		};
		let Ok(timestamp) = object_time(timing, datagram.group_id, 0, tie) else {
			tracing::debug!(
				alias = datagram.track_alias,
				group = datagram.group_id,
				"dropping a datagram whose timestamp is out of range"
			);
			return Ok(None);
		};
		// The Group ID rides beside the datagram, so a relay forwards it unchanged.
		if let Err(err) = producer.write_wire(crate::datagram::Datagram::new(timestamp, payload), datagram.group_id) {
			tracing::debug!(%err, "dropping a datagram the track refused");
		}
		Ok(None)
	}
}

/// Mark where the track ends, as an END_OF_TRACK object said.
///
/// PUBLISH_DONE carries no end location, so this is what lets a subscriber
/// learn the end before the live edge reaches it. A boundary at or below a group already
/// received is the publisher breaking its own end, which no later group can repair. A
/// marker that lands after the subscription already ended (its grace expired) changes
/// nothing. A marker carrying properties has nowhere to keep them, since the end is
/// track-level, so the track is refused rather than lose them.
fn end_track(track: &mut track::Producer, end: track::Position, properties: bool) -> Result<(), Error> {
	if properties {
		tracing::warn!(?end, "END_OF_TRACK properties are unsupported");
		let _ = track.clone().abort(Error::Stream(crate::StreamError::NotSupported));
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	// Lower groups may still be on the wire, behind the one that carried the end: the
	// received copy holds readers at a hole for the grace.
	if let Err(err) = track.finish_at(end) {
		tracing::warn!(%err, ?end, "invalid END_OF_TRACK");
		let _ = track.clone().abort(Error::ProtocolViolation);
		return Err(Error::ProtocolViolation);
	}
	Ok(())
}

/// How [`Subscriber::open_group`] resolved a subgroup stream.
enum Opened {
	/// The group producer the stream writes into, the Object ID the stream starts at, and the
	/// one below which the group already holds its objects.
	Group {
		producer: group::Producer,
		start: u64,
		repeated: u64,
	},
	/// A standalone terminal marker, which creates no payload group, and whether it
	/// carried properties.
	EndOfTrack { object: u64, properties: bool },
}

impl Opened {
	/// A stream starting at `start` that repeats nothing `producer` holds.
	fn group(producer: group::Producer, start: u64) -> Self {
		Self::Group {
			producer,
			start,
			repeated: 0,
		}
	}
}

/// How a subgroup stream ended cleanly.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
	/// The stream finished, or carried an explicit end of group.
	Group,
	/// It carried an END_OF_TRACK after the group's last object, and whether that
	/// marker carried properties.
	Track { object: u64, properties: bool },
}

use super::object::{END_OF_GROUP, END_OF_TRACK};

/// The start of a subgroup stream's first object, peeked before its group is created.
#[derive(Debug, Clone, Copy)]
struct FirstObject {
	/// The Object ID, which the first object's delta is.
	id: u64,
	end_of_track: bool,
	has_properties: bool,
}

/// [`FirstObject`] for a stream whose objects carry extensions, or don't.
#[derive(Debug)]
struct PeekFirst<const EXTENSIONS: bool>(FirstObject);

/// The first Object ID alone, which names a compact stream's subgroup.
#[derive(Debug)]
struct PeekId(u64);

impl<'a> Decode<'a, Version> for PeekId {
	fn decode(buf: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		Ok(Self(buf.varint()?))
	}
}

impl<'a, const EXTENSIONS: bool> Decode<'a, Version> for PeekFirst<EXTENSIONS> {
	fn decode(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let id = buf.varint()?;
		let has_properties = if EXTENSIONS {
			let ObjectExtensionsLength(size) = ObjectExtensionsLength::decode(buf, version)?;
			buf.slice(size)?;
			size != 0
		} else {
			false
		};
		let size = buf.varint()?;
		let end_of_track = size == 0 && buf.varint()? == END_OF_TRACK;
		Ok(Self(FirstObject {
			id,
			end_of_track,
			has_properties,
		}))
	}
}

/// Receives one subgroup stream into its subscription's track.
pub(super) struct RecvGroup {
	state: RecvGroupState,
}

#[kio::machine(self.state: RecvGroupState)]
impl RecvGroup {
	pub(super) fn new() -> Self {
		Self {
			state: RecvGroupState::Start,
		}
	}

	pub(super) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Poll<Result<(), Error>> {
		let group: ietf::GroupHeader = wait!(Header => stream.poll_decode(waiter))?;
		// Parked below every other stream until its alias resolves, so a full window stops it
		// before the SUBSCRIBE_OK or PUBLISH it waits on.
		stream.set_priority(crate::priority::RECV_PARKED);

		if group.sub_group_id != 0 {
			tracing::warn!(sub_group_id = %group.sub_group_id, "subgroup ID is not supported, dropping stream");
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
		}

		// SUBSCRIBE_OK or PUBLISH can be reordered behind this stream. Hold only the
		// subgroup header while waiting so the data stream cannot consume flow control.
		let aliases = this.state.lock().aliases.consume();
		let mut resolving: ResolveAlias = ResolveAlias::new(&this.runtime, aliases, group.track_alias);
		// Unread meanwhile, so a reset or an eviction would otherwise go unseen, and an evicted
		// stream holds further eviction off until it is stopped.
		let resolved = wait!(Resolve => match resolving.poll(waiter) {
			Poll::Ready(resolved) => Poll::Ready(Ok(resolved)),
			Poll::Pending => {
				stream.park();
				stream.poll_reset(waiter).map(Err)
			}
		})?;
		let request_id = match resolved {
			Ok(request_id) => request_id,
			// Ours: we cancelled the subscription and the publisher has not stopped yet.
			Err(err @ Error::Stream(crate::StreamError::Cancel)) => {
				tracing::debug!(track_alias = %group.track_alias, "dropping group for a cancelled subscription");
				return Poll::Ready(Err(err));
			}
			// Theirs: nothing ever bound this alias. Either the publisher sent data for a
			// track it never acknowledged, or SUBSCRIBE_OK is more than a timeout behind.
			Err(err) => {
				tracing::warn!(
					track_alias = %group.track_alias,
					timeout = ?TRACK_ALIAS_TIMEOUT,
					"unknown track alias: no SUBSCRIBE_OK bound it"
				);
				return Poll::Ready(Err(err));
			}
		};

		let state = this.state.lock();
		let held = state
			.subscribes
			.get(&request_id)
			.ok_or(Error::Stream(crate::StreamError::NotFound))?;
		let mut track: track::Producer = held
			.producer
			.clone()
			.ok_or(Error::Stream(crate::StreamError::NotFound))?;
		let timing: Option<Timescale> = held.timing;
		let fill: kio::Producer<Fill> = held.fill.clone();
		let headless: bool = held.headless_through.is_some_and(|through| group.group_id <= through);
		// Every data stream counts toward PUBLISH_DONE's Stream Count, even one dropped
		// below, and the subscription's end waits until it is read.
		let mut reading: Reading = Reading::open(&held.tail, Some(group.group_id), this.runtime.now());
		drop(state);
		let (priority, order) = track.subscription().map_or((0, Default::default()), |sub| {
			(sub.policy().priority, sub.policy().order)
		});
		stream.set_priority(crate::priority::recv_group(priority, group.group_id, order));

		// Peek before creating a group: a standalone END_OF_TRACK has no payload
		// group, and a fill may already own the prefix.
		//
		// The peek inside blocks until the publisher produces the group's first object, so
		// race it against the subscription going away the same way the group read below is.
		// Otherwise dropping the local subscriber cannot end this handler.
		let passthrough: bool = !fill.read().outstanding();
		let mut opening: track::Producer = track.clone();
		let mut open: OpenGroup = OpenGroup::new(headless, timing.is_some());
		let opened = wait!(Open => match poll_gone(track, fill, waiter) {
			Poll::Ready(err) => Poll::Ready(Err(err)),
			Poll::Pending => open.poll(waiter, stream, opening, fill, group, reading),
		});
		let opened = match opened {
			// The group is at or past the end the publisher declared, which no later stream
			// can repair.
			Err(Error::Closed) => {
				tracing::warn!(group = group.group_id, "group past the declared end of track");
				let _ = track.abort(Error::ProtocolViolation);
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			Err(Error::MalformedTrack) => {
				tracing::warn!(group = group.group_id, "malformed track");
				let _ = track.abort(Error::MalformedTrack);
				return Poll::Ready(Err(Error::MalformedTrack));
			}
			Err(err) => return Poll::Ready(Err(err)),
			Ok(opened) => opened,
		};
		let (producer, start, repeated) = match opened {
			Opened::Group {
				producer,
				start,
				repeated,
			} => (producer, start, repeated),
			// A standalone terminal carries a Location, not a payload group.
			Opened::EndOfTrack { object, properties } => {
				let end = if timing.is_some() && object > 0 {
					let frame = track
						.consume()
						.peek_group(group.group_id)
						.filter(|existing| existing.is_finished())
						.map(|existing| existing.timed_frame(object).unwrap_or(existing.frame_count() as u64));
					timed_track_end(group.group_id, frame)?
				} else {
					track::Position::new(group.group_id, object)
				};
				return Poll::Ready(end_track(&mut track, end, properties));
			}
		};

		if passthrough || producer.wire().is_none() {
			let first_id = start.max(producer.frame_count() as u64);
			producer.set_wire(group::Wire {
				sparse: false,
				first_object: group.flags.first_object && first_id == start,
				first_id,
				extensions: group.flags.has_extensions,
				has_end: group.flags.has_end,
				hole: None,
				last: None,
			})?;
		}

		// Guarded: this handler can be dropped at any wait below, and a group producer
		// that dies without a terminal leaves its consumer waiting on nothing.
		let mut producer: crate::recv::Group = crate::recv::Group::new(producer);
		let observing: group::Handle = producer.handle().clone();

		let mut ingest: GroupIngest = GroupIngest::new(this.version, &group, timing);
		ingest.expected_first = Some(start);
		ingest.repeated = repeated;
		ingest.track = Some(track.clone());
		let res = wait!(Ingest => {
			if let Poll::Ready(err) = track.poll_aborted(waiter) {
				Poll::Ready(Err(err))
			} else if let Poll::Ready(err) = observing.poll_aborted(waiter) {
				Poll::Ready(Err(err))
			} else {
				ingest.poll(stream, producer, waiter)
			}
		});

		let res = match res {
			Err(err @ Error::Stream(crate::StreamError::Cancel)) => {
				let _ = producer.abort(err);
				Ok(())
			}
			// The peer's fault: a group we cannot carry, or one it sent malformed.
			Err(
				err @ (Error::Stream(crate::StreamError::NotSupported)
				| Error::Session(SessionError::ProtocolViolation)
				| Error::Decode(_)
				| Error::WrongSize
				| Error::Stream(crate::StreamError::FrameTooLarge)
				| Error::Stream(crate::StreamError::GroupTooLarge)),
			) => {
				tracing::warn!(%err, group = %producer.key, "refusing group");
				let _ = producer.abort(err.clone());
				// Return the refusal to the dispatcher so it sends STOP_SENDING.
				Err(err)
			}
			// The track is malformed, not just this group, so no later group is trusted.
			Err(Error::MalformedTrack) => {
				tracing::warn!(group = %producer.key, "malformed track");
				let _ = producer.abort(Error::MalformedTrack);
				let _ = track.abort(Error::MalformedTrack);
				Err(Error::MalformedTrack)
			}
			// The peer reset the stream, the transport failed, or the track went away.
			Err(err) => {
				tracing::debug!(%err, group = %producer.key, "group error");
				match stream.evicted() {
					true => producer.evict(),
					false => {
						let _ = producer.abort(err);
					}
				}
				Ok(())
			}
			Ok(ended) => {
				// A standalone tail has no frame ordinal for its first object. Consume GROUP_FIN
				// but never advertise this copy as whole. A stitched group retains its head's wire state.
				let tail = producer
					.wire()
					.is_some_and(|wire| !wire.first_object && wire.first_id > 0);
				let frames = (timing.is_some() && !tail && matches!(ended, Ended::Track { .. }))
					.then(|| producer.frame_count() as u64);
				if tail {
					producer.finish()?;
				} else {
					finish_group(producer)?;
				}
				if let Ended::Track { object, properties } = ended {
					let end = if timing.is_some() {
						timed_track_end(group.group_id, frames)?
					} else {
						track::Position::new(group.group_id, object)
					};
					end_track(&mut track, end, properties)?;
				}
				Ok(())
			}
		};
		// Held until the group settles above, so a frame the track or group cut short drops
		// into an already-aborted group instead of reporting a loss, and the stream counts
		// toward the subscription's end for as long as it is read.
		drop((ingest, reading));
		Poll::Ready(res)
	}
}

/// Resolves a subgroup stream to the group producer it writes into, and the Object ID it
/// starts at.
///
/// The first object is peeked before any producer exists, since a standalone
/// END_OF_TRACK carries no payload group. Normally the stream then starts the
/// group. While a fill is outstanding it may instead be the tail of the group the fill
/// fetch stream began, which the first Object ID decides.
struct OpenGroup {
	/// Whether a fill an update replaced failed to head this group, or a later one.
	headless: bool,
	/// Whether `ID_TIMESCALE` was declared, allowing sparse Object IDs.
	timed: bool,
	step: OpenStep,
}

enum OpenStep {
	/// Peeking the compact form's first Object ID, which names its subgroup.
	PeekId,
	/// Handing a promised head to its live tail on the subgroup header alone.
	ClaimEarly,
	/// Peeking the first object.
	PeekFirst,
	/// Claiming the head a mid-group stream continues, from its first Object ID if it has one.
	ClaimTail(Option<u64>),
	/// A standalone END_OF_TRACK: consuming its marker, then refusing any byte past it.
	EndOfTrack { object: u64, properties: bool },
}

impl OpenGroup {
	fn new(headless: bool, timed: bool) -> Self {
		Self {
			headless,
			timed,
			step: OpenStep::PeekId,
		}
	}

	/// Whether a stream with no objects ends a group it never claimed to start, while no fill
	/// failed to head that group. It proves nothing about what the group holds, which another
	/// stream or fill delivers, so it opens no group and gives none up.
	fn cut(&self, start: Option<u64>, header: &ietf::GroupHeader, fill: &kio::Producer<Fill>) -> bool {
		let key = header.group_id;
		let cut = start.is_none() && !header.flags.first_object && !self.headless && !fill.read().headless(key);
		if cut {
			tracing::debug!(key, "ignoring an empty stream for a group it does not start");
		}
		cut
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
		fill: &kio::Producer<Fill>,
		header: &ietf::GroupHeader,
		reading: &mut Reading,
	) -> Poll<Result<Opened, Error>> {
		let key = header.group_id;
		let headless = || self.headless || fill.read().headless(key);
		// Stats (groups/frames/bytes) are counted in the model as the group is written,
		// through the tagged `track::Producer`. A group the copy already holds arrived twice,
		// and the model has one producer per group, so the second stream is refused.
		let create = |track: &mut track::Producer| {
			track
				.claim_unopened(group::Info { start: key })?
				.ok_or(Error::Duplicate)
		};

		loop {
			match self.step {
				OpenStep::PeekId => {
					// The compact form names the subgroup by its first Object ID, so check it
					// before the rest of the object can fail and open the group as subgroup 0. A
					// stream with no objects names none, and a failed read fails again in the
					// full peek below.
					if header.flags.has_subgroup_object
						&& let Ok(Some(PeekId(id))) = ready!(stream.poll_decode_peek_maybe::<PeekId>(waiter))
						&& id != 0
					{
						tracing::warn!(sub_group_id = id, "subgroup ID is not supported, dropping stream");
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}

					// The subgroup header is enough to hand a promised head to its live tail.
					// Waiting for the next object would hold every later range update on a quiet
					// group.
					let outstanding = fill.read().outstanding();
					self.step = match !header.flags.first_object && !header.flags.has_subgroup_object && outstanding {
						true => OpenStep::ClaimEarly,
						false => OpenStep::PeekFirst,
					};
				}
				OpenStep::ClaimEarly => {
					let claimed = poll_claim_fill(fill, track, key, None, self.timed, reading, waiter);
					if claimed.is_pending() {
						// The fill may need the credit of whatever this stream leaves unread.
						stream.park();
					}
					if let Some((producer, next)) = ready!(claimed)? {
						return Poll::Ready(Ok(Opened::group(producer, next)));
					}
					self.step = OpenStep::PeekFirst;
				}
				OpenStep::PeekFirst => {
					let peeked = match header.flags.has_extensions {
						true => ready!(stream.poll_decode_peek_maybe::<PeekFirst<true>>(waiter))
							.map(|peek| peek.map(|peek| peek.0)),
						false => ready!(stream.poll_decode_peek_maybe::<PeekFirst<false>>(waiter))
							.map(|peek| peek.map(|peek| peek.0)),
					};
					let first = match peeked {
						Ok(first) => first,
						// The header arrived, so the stream counts toward the track's end. Abort
						// the group it named rather than let the track end clean without it. A
						// fill that already holds the group reports it through its own producer.
						Err(err) => {
							if let Ok(group) = create(track) {
								let _ = group.handle().abort_received(err.clone());
							}
							return Poll::Ready(Err(err));
						}
					};
					if let Some(first) = first.filter(|first| first.end_of_track) {
						// Only the stream's end may follow the track's end: an object past it
						// makes the track malformed.
						match header.flags.has_extensions {
							true => ready!(stream.poll_decode::<PeekFirst<true>>(waiter)).map(drop)?,
							false => ready!(stream.poll_decode::<PeekFirst<false>>(waiter)).map(drop)?,
						}
						self.step = OpenStep::EndOfTrack {
							object: first.id,
							properties: first.has_properties,
						};
						continue;
					}

					// Without a fill, a relay preserves the subgroup's first Object ID and
					// FIRST_OBJECT claim independently. Plain readers see only frame ordinals. A
					// head that was owed and never came is the exception: the stream is the same
					// unstitchable tail it is when it arrives before the fill settles, below,
					// unless an actual object starts the group at zero or claims FIRST_OBJECT.
					// An empty stream proves neither, even with FIRST_OBJECT set.
					if !fill.read().outstanding() {
						let start = first.map(|first| first.id);
						if self.cut(start, header, fill) {
							return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
						}
						if start.is_none_or(|id| id != 0 && !header.flags.first_object) && headless() {
							tracing::warn!(key, start, "no fill to stitch a mid-group stream onto");
							// Never arriving whole, the group is dropped so readers stop owing it.
							track.give_up(key..key + 1, crate::track::Hole::Drop);
							return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
						}
						return Poll::Ready(Ok(Opened::group(create(track)?, start.unwrap_or(0))));
					}

					// The first object's ID delta is its absolute Object ID (see `next_object_id`).
					match first.map(|first| first.id) {
						// A group delivered from its start stands alone, unless the fill already
						// headed this very key: a REQUEST_UPDATE after the one that asked for the
						// fill serves its range again. The model has one producer per group, so
						// this stream continues the head past the objects it holds, and the tail
						// the head waited for is the duplicate. A stream claiming
						// FIRST_OBJECT past Object ID 0 opens it too: the ingest refuses one whose
						// first object misses a timed group's Group ID.
						Some(id) if id == 0 || (header.flags.first_object && self.timed) => {
							let head = fill
								.write()
								.map_err(|_| Error::Stream(crate::StreamError::Cancel))?
								.claim(key, None, self.timed)?;
							return Poll::Ready(Ok(match head {
								Some((producer, repeated)) => Opened::Group {
									producer,
									start: id,
									repeated,
								},
								None => Opened::group(create(track)?, id),
							}));
						}
						// A group starting partway through is the tail of one the fill began, and
						// without that head it has a hole at the front. A stream that ends without
						// an object: the group is over and had nothing outside the fill's range,
						// so the head it delivered is the whole group.
						start => self.step = OpenStep::ClaimTail(start),
					}
				}
				OpenStep::EndOfTrack { object, properties } => {
					if ready!(stream.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					return Poll::Ready(Ok(Opened::EndOfTrack { object, properties }));
				}
				OpenStep::ClaimTail(start) => {
					let claimed = poll_claim_fill(fill, track, key, start, self.timed, reading, waiter);
					if claimed.is_pending() {
						stream.park();
					}
					let claimed = ready!(claimed)?;
					return Poll::Ready(match (start, claimed) {
						(Some(start), Some((producer, _))) => Ok(Opened::group(producer, start)),
						(None, Some((producer, next))) => Ok(Opened::group(producer, next)),
						(None, None) if self.cut(start, header, fill) => {
							Err(Error::Stream(crate::StreamError::NotSupported))
						}
						(None, None) if !headless() => Ok(Opened::group(create(track)?, 0)),
						(start, None) => {
							tracing::warn!(key, start, "no fill to stitch a mid-group stream onto");
							track.give_up(key..key + 1, crate::track::Hole::Drop);
							Err(Error::Stream(crate::StreamError::NotSupported))
						}
					});
				}
			}
		}
	}
}

/// Take the head the fill fetch stream delivered for `key`, once it has finished
/// writing it.
///
/// The model has one producer per group, so this is the handoff: the fill owns the
/// producer while it writes objects `0..next`, and the subgroup stream carrying the rest
/// picks it up here. `start` is the Object ID that stream begins at, or `None` when it
/// carries no objects at all and simply ends the group.
///
/// Waiting is what keeps the two streams from interleaving into one producer. It ends
/// with the subscription, so a publisher that promises a fill and never delivers one
/// costs this stream and nothing else. Meanwhile this stream stops holding the
/// subscription's end open: the fill's own stream holds it if its header arrived, and
/// the grace gives up on it if not.
fn poll_claim_fill(
	fill: &kio::Producer<Fill>,
	track: &track::Producer,
	key: u64,
	start: Option<u64>,
	timed: bool,
	reading: &mut Reading,
	waiter: &kio::Waiter,
) -> Poll<Result<Option<(group::Producer, u64)>, Error>> {
	reading.park();
	let settled = ready!(match track.poll_aborted(waiter) {
		Poll::Ready(err) => Poll::Ready(Err(err)),
		Poll::Pending => fill
			.poll(waiter, |fill| match **fill {
				Fill::Requested | Fill::Serving(_) | Fill::Active => Poll::Pending,
				Fill::Ready { .. } | Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended =>
					Poll::Ready(()),
			})
			.map(|settled| match settled {
				Ok(_) => Ok(()),
				// Fill is never explicitly closed, and this task holds a producer.
				Err(_) => {
					debug_assert!(false, "fill closed while a receive task owns it");
					Err(Error::Stream(crate::StreamError::Cancel))
				}
			}),
	});
	// Hold the end open again before taking the head: once the fill is claimed, this
	// stream is the only thing saying the group is still being read.
	reading.resume();
	settled?;
	Poll::Ready(
		fill.write()
			.map_err(|_| {
				debug_assert!(false, "fill closed while claiming its head");
				Error::Stream(crate::StreamError::Cancel)
			})?
			.claim(key, start, timed),
	)
}

/// Pumps moq-transport subgroup objects from a reader into a group producer:
/// the id delta, the extension headers, the size, the status for empty objects, and the
/// streamed payload.
pub(crate) struct GroupIngest {
	/// The track a Prior Group ID Gap skips keys on, none to ignore it.
	pub(crate) track: Option<track::Producer>,
	has_extensions: bool,
	/// The stream claims the group's first object (FIRST_OBJECT).
	first_object: bool,
	timing: Option<Timescale>,
	version: Version,
	prior_object: Option<u64>,
	/// The live tail must begin exactly after the filled head, even if it is quiet.
	pub(crate) expected_first: Option<u64>,
	/// The group already holds every object below this ID, so this stream's copies of them are
	/// read past.
	repeated: u64,
	properties: crate::model::object::Properties,
	/// The property list `properties` was read from, for a status object, which has no frame.
	raw: bytes::Bytes,
	gap: Option<u64>,
	/// The object's Prior Group ID Gap, applied only once the object proves to be a frame.
	group_gap: Option<u64>,
	/// The object's Timestamp Tie (`0x40B72`), subtracted from `Group ID + Object ID`.
	tie: Option<u64>,
	group_fin: bool,
	inflated: Option<u64>,
	phase: IngestPhase,
}

enum IngestPhase {
	/// Reading the object id delta. Stream end here ends the group.
	Delta,
	/// Reading the extension block's size.
	ExtSize,
	/// Reading (and decoding or discarding) the extension block.
	ExtBytes { size: usize },
	/// Reading the object size.
	Size,
	/// Reading the status of an empty object.
	Status,
	/// Waiting to admit the object, or an empty one's properties, until the group's
	/// fastest reader leaves room for it.
	Admit { header: frame::Header },
	/// Streaming the object payload.
	Payload { frame: frame::Producer },
	/// Reading past the payload of an object the group already holds.
	Skip(SkipPayload),
	/// An explicit end-of-group or end-of-track status arrived, so only the stream end may
	/// follow.
	Finished(Ended),
}

impl GroupIngest {
	pub(crate) fn new(version: Version, group: &ietf::GroupHeader, timescale: Option<Timescale>) -> Self {
		Self {
			track: None,
			has_extensions: group.flags.has_extensions,
			first_object: group.flags.first_object,
			timing: timescale,
			version,
			prior_object: None,
			expected_first: None,
			repeated: 0,
			properties: Default::default(),
			raw: bytes::Bytes::new(),
			gap: None,
			group_gap: None,
			tie: None,
			group_fin: false,
			inflated: None,
			phase: IngestPhase::Delta,
		}
	}
}

impl Subscriber {
	/// Read a fill fetch stream, or a group FETCH's; see [`RecvFill`].
	#[cfg(test)]
	pub async fn recv_fill(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Result<(), Error> {
		let mut recv = RecvFill::new();
		kio::wait(|waiter| recv.poll(waiter, self, stream)).await
	}

	/// Read the fill's objects into a group producer of its own; see [`RunFill`].
	#[cfg(test)]
	async fn run_fill(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
		timescale: Option<Timescale>,
		multiple: bool,
	) -> Result<Fill, Error> {
		let timing = timescale;
		let mut fill = RunFill::new(self.version, timing, multiple, 0..0);
		kio::wait(|waiter| fill.poll(waiter, stream, track)).await
	}
}

/// Reads a fill fetch stream: the head of the group a subscription joins part way through.
///
/// A draft-22 fill answers the FILL_PARAMETERS we sent and is named by the SUBSCRIBE's
/// Request ID. A draft-18 joining FETCH has its own request id, mapped back to that
/// subscription. Unlike a subgroup stream it needs no track alias. It writes the objects
/// into a group producer of its own and hands that to the subgroup stream carrying the
/// rest of the group; see [`Fill`]. A reset stream is the publisher's fill-failure
/// signal, and arrives here as a read error, which drops the head and the join with it.
/// A group FETCH's stream is handed to [`RecvGroupFetch`] instead.
pub(super) struct RecvFill {
	state: RecvFillState,
}

#[kio::machine(self.state: RecvFillState)]
impl RecvFill {
	pub(super) fn new() -> Self {
		Self {
			state: RecvFillState::Start,
		}
	}

	pub(super) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Poll<Result<(), Error>> {
		// The dispatcher peeked the stream type to get here.
		wait!(Kind => stream.poll_varint(waiter))?;
		let request_id: RequestId =
			wait!(Header => stream.poll_decode::<ietf::FetchHeader>(waiter).map_ok(|header| header.request_id))?;

		let group_fetch: Option<RecvGroupFetch> = this
			.state
			.lock()
			.group_fetches
			.get(&request_id)
			.cloned()
			.map(|slot| RecvGroupFetch::new(this.version, slot));
		wait!(GroupFetch => match group_fetch {
			Some(fetch) => return fetch.poll(waiter, stream),
			None => Poll::Ready(()),
		});

		let lookup = this.state.lock();
		// A draft-22 fill is named by the SUBSCRIBE's request id. A draft-18 joining
		// FETCH has its own id, which `fetches` maps back to that subscription.
		let joined = lookup.fetches.get(&request_id).copied();
		let subscribe_id: RequestId = joined.map(FillRequest::subscription).unwrap_or(request_id);
		let entry = lookup
			.subscribes
			.get(&subscribe_id)
			.ok_or(Error::Stream(crate::StreamError::NotFound))?;
		// Once an update owns the fill, a delayed initial fill cannot claim its slot.
		if joined.is_none() && entry.fetch_id.is_some() {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
		}
		// A fill is one of the subscription's own data streams, so PUBLISH_DONE counts
		// it. A joining FETCH is a request of its own.
		let multiple: bool = !matches!(joined, Some(FillRequest::Joining(_)));
		let counted: Option<Reading> = multiple.then(|| Reading::open(&entry.tail, None, this.runtime.now()));
		let fill: kio::Producer<Fill> = entry.fill.clone();
		drop(lookup);

		// SUBSCRIBE_OK declares the units these object timestamps are in, and this stream can
		// be reordered ahead of it. Taking the fill in the same step is what refuses a second
		// stream for a request that asked for one fill.
		let timing: Option<Timescale> = wait!(Accept => {
			let accepted = fill.poll(waiter, |fill| match **fill {
				Fill::Requested => Poll::Pending,
				_ => Poll::Ready(()),
			});

			match accepted {
				Poll::Ready(Ok(mut fill)) => Poll::Ready(match *fill {
					Fill::Serving(timing) => {
						*fill = Fill::Active;
						Ok(timing)
					}
					// We requested no fill, or this is a second stream answering the one we
					// did. Either way its objects would duplicate a group already in flight.
					_ => Err(Error::Stream(crate::StreamError::NotSupported)),
				}),
				// Fill is never explicitly closed, and this task holds a producer.
				Poll::Ready(Err(_)) => {
					debug_assert!(false, "fill closed while a receive task owns it");
					Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
				}
				Poll::Pending => {
					// The SUBSCRIBE_OK may need the credit of whatever this stream leaves unread.
					stream.park();
					Poll::Pending
				}
			}
		})?;
		let filling: Filling = Filling(fill.clone());
		// A fill stream can overtake SUBSCRIBE_OK. The fill gate above is released only
		// after that response commits track Info and installs the producer.
		let installed = this.state.lock().subscribes.get(&subscribe_id).map(|subscription| {
			(
				subscription.producer.clone(),
				subscription.fill_largest,
				subscription.fill_groups(),
			)
		});
		let Some((Some(producer), fill_largest, fill_groups)) = installed else {
			// The guard cancels an unfinished head before the count lets the end go.
			drop(filling);
			drop(counted);
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
		};
		let track: track::Producer = producer;
		let largest: Option<u64> = fill_largest;

		// Race the peer's stream against the subscription going away, the same way a
		// subgroup stream is served. Otherwise a peer that stalls partway through a payload
		// keeps this handler and its stream alive for as long as it cares to: aborting the
		// track does not close a group producer, since those lifecycles are independent.
		let serving: track::Producer = track.clone();
		let run: RunFill = RunFill::new(this.version, timing, multiple, fill_groups);
		let res = wait!(Serve => match poll_gone(track, fill, waiter) {
			Poll::Ready(err) => Poll::Ready(Err(err)),
			Poll::Pending => run.poll(waiter, stream, serving),
		});

		let head = match res.and_then(|head| head.settle(largest)) {
			Ok(head) => head,
			Err(err) => {
				if let Ok(mut state) = fill.write()
					&& !matches!(*state, Fill::Cancelled)
				{
					*state = Fill::failed(largest);
				}
				// As for a subgroup object: the track is malformed, not just this fill.
				if matches!(err, Error::MalformedTrack) {
					let _ = track.abort(Error::MalformedTrack);
				}
				drop(filling);
				drop(counted);
				return Poll::Ready(Err(err));
			}
		};

		// The subscription can end while the head is being written, and its teardown cannot
		// reach a producer this task still owns. So the handoff is where that is settled.
		let res = match fill.write() {
			Ok(mut state) => {
				state.install(head);
				Ok(())
			}
			// Fill is never explicitly closed, and this task holds a producer.
			Err(_) => {
				debug_assert!(false, "fill closed while installing its head");
				let mut head = head;
				head.cancel();
				Err(Error::Stream(crate::StreamError::Cancel))
			}
		};
		// Held to the end, the guard dropping first: it cancels an unfinished head before the
		// count, which holds the subscription's end open while this stream is read, lets go.
		drop(filling);
		drop(counted);
		Poll::Ready(res)
	}
}

/// Reads a fill's objects into a group producer of its own.
///
/// Ready with the head for the live tail to claim, or [`Fill::Done`] when the stream
/// carried no objects at all. Aborts the producer on the way out of an error, since a
/// half-written head is a group with no end.
///
/// Earlier groups finish at the next group's first object; the final group's head
/// waits for its live tail. A Prior Object ID Gap accounts for every missing ID.
///
/// A widening's fill settles every group it was asked for: one it never brings, as an End of
/// Range or the stream's end says, is reported to the track, so a reader owed it asks for it
/// on its own rather than waiting on a subscription that already passed it.
struct RunFill {
	version: Version,
	timing: Option<Timescale>,
	/// Whether the stream may carry several groups, as a widening's fill does.
	multiple: bool,
	/// The groups the fill was asked for and has not brought or reported yet.
	owed: std::ops::Range<u64>,
	/// The group being written, the next Object ID it expects, and its producer.
	head: Option<(u64, u64, crate::recv::Group)>,
	prior_group: Option<u64>,
	/// A group the copy already owns, read past, and the next Object ID it expects.
	skipped: Option<(u64, u64)>,
	budget: kio::coop::Budget,
	first: bool,
	/// The prior entry was an End of Group, so the current group takes no more objects.
	ended: bool,
	/// The Object ID after the prior entry, when that was an End of Range.
	marked: Option<u64>,
	step: FillStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
enum FillStep {
	/// Reading the next object's header.
	Header,
	/// Yielding before taking in the object just read.
	Yield(FetchedObject),
	/// Yielding after an End of Group or End of Range, so a run of them is paced like objects.
	Pace,
	/// Reading past an object of a group the copy already owns.
	Skip(SkipPayload, u64),
	/// Writing an object's payload into the head.
	Payload(FetchPayloadRecv, u64),
}

impl RunFill {
	fn new(version: Version, timing: Option<Timescale>, multiple: bool, owed: std::ops::Range<u64>) -> Self {
		Self {
			version,
			timing,
			multiple,
			owed,
			head: None,
			prior_group: None,
			skipped: None,
			budget: kio::coop::Budget::new(32),
			first: true,
			ended: false,
			marked: None,
			step: FillStep::Header,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
	) -> Poll<Result<Fill, Error>> {
		let res = ready!(self.poll_objects(waiter, stream, track));
		self.account(track, self.owed.end, false);
		Poll::Ready(match res {
			Ok(()) => Ok(match self.head.take() {
				Some((key, next, producer)) => Fill::Ready {
					key,
					next,
					producer: producer.into_inner(),
				},
				None => Fill::Done,
			}),
			Err(err) => {
				if let Some((_, _, producer)) = self.head.take() {
					// The transport evicting the stream here is this side's cache policy, not the
					// peer's reset.
					match stream.evicted() {
						true => producer.evict(),
						false => {
							let _ = producer.abort(err.clone());
						}
					}
				}
				Err(err)
			}
		})
	}

	/// Decode fetch objects into `head`, creating its group from the first object's
	/// absolute IDs.
	fn poll_objects(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.step {
				FillStep::Header => {
					let object = match ready!(poll_fetch_object(stream, self.first, waiter))? {
						None => return Poll::Ready(Ok(())),
						// A fill ends where its subscription starts, which then says where
						// the group ends.
						Some(Fetched::End { .. }) => {
							self.ended = true;
							self.step = FillStep::Pace;
							continue;
						}
						Some(Fetched::Range {
							nonexistent,
							group,
							object,
						}) => {
							self.end_range(track, nonexistent, group, object)?;
							self.step = FillStep::Pace;
							continue;
						}
						Some(Fetched::Object(object)) => object,
					};
					// Past an End of Group only an object that names another group can follow.
					if std::mem::take(&mut self.ended) && object.group.is_none() {
						tracing::warn!("a fill object continues a group past its End of Group");
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					self.first = false;
					self.step = FillStep::Yield(object);
				}
				FillStep::Yield(_) => {
					ready!(self.budget.poll_yield(waiter));
					let FillStep::Yield(object) = std::mem::replace(&mut self.step, FillStep::Header) else {
						unreachable!()
					};
					self.step = self.take(object, track)?;
				}
				FillStep::Pace => {
					ready!(self.budget.poll_yield(waiter));
					self.step = FillStep::Header;
				}
				FillStep::Skip(skip, id) => {
					ready!(skip.poll(waiter, stream))?;
					let (_, next) = self.skipped.as_mut().expect("skipping a group");
					*next = id.checked_add(1).ok_or(Error::ProtocolViolation)?;
					self.step = FillStep::Header;
				}
				FillStep::Payload(recv, id) => {
					let (_, next, producer) = self.head.as_mut().expect("the head was created above");
					ready!(recv.poll(waiter, stream, producer))?;
					*next = id.checked_add(1).ok_or(Error::ProtocolViolation)?;
					self.step = FillStep::Header;
				}
			}
		}
	}

	/// Report the groups still owed below `end`, which the fill will not bring: never
	/// produced when `nonexistent`, else unknown.
	fn account(&mut self, track: &track::Producer, end: u64, nonexistent: bool) {
		let groups = self.owed.start..end.min(self.owed.end);
		if groups.is_empty() {
			return;
		}
		self.owed.start = groups.end;
		match nonexistent {
			// A group that arrived was produced after all, so it stays.
			true => drop(track.skip_received(groups)),
			false => track.drop_received(groups, Vec::new()),
		}
	}

	/// Take an End of Range, its IDs as the wire spells them. One reaching into a later group
	/// ends the current one and says what became of every group after it through its own. One
	/// within the current group leaves nothing to follow there, so a suffix never produced
	/// keeps the head and any other loses it.
	fn end_range(&mut self, track: &track::Producer, nonexistent: bool, group: u64, object: u64) -> Result<(), Error> {
		let next = self
			.marked
			.or(self.head.as_ref().map(|(_, next, _)| *next))
			.or(self.skipped.map(|(_, next)| next))
			.unwrap_or(0);
		let (group, at) = resolve_range(self.version, self.prior_group, next, group, object)?;
		let current = self.prior_group == Some(group);
		if self.prior_group.is_some_and(|prior| group < prior)
			|| (current && (at < next || std::mem::take(&mut self.ended)))
		{
			tracing::warn!(group, "a fill's End of Range is out of order");
			return Err(Error::ProtocolViolation);
		}
		if !current {
			// A joining FETCH answers one group, whose tail is still to come.
			if !self.multiple {
				return Err(Error::Stream(crate::StreamError::NotSupported));
			}
			if let Some((_, _, producer)) = self.head.take() {
				finish_group(producer)?;
			}
			self.skipped = None;
			self.account(track, group.saturating_add(1), nonexistent);
		} else if !nonexistent && let Some((_, _, producer)) = self.head.take() {
			let _ = producer.abort(Error::Stream(crate::StreamError::NotFound));
		}
		self.ended = false;
		self.prior_group = Some(group);
		self.marked = Some(at.checked_add(1).ok_or(Error::ProtocolViolation)?);
		// Nothing carries over from the range, so the next object names its group.
		self.first = true;
		Ok(())
	}

	/// Take in one object's header, opening its group when it starts one, and say how its
	/// payload is read.
	fn take(&mut self, object: FetchedObject, track: &mut track::Producer) -> Result<FillStep, Error> {
		if !object.datagram && !object.subgroup_ok {
			tracing::warn!("subgroup ID is not supported, dropping fill");
			return Err(Error::Stream(crate::StreamError::NotSupported));
		}

		// Object ID still keys off whether the wire Group ID field was present.
		let group = resolve_fetch_group(self.prior_group, object.group)?;
		if let (Some(prior), Some(group)) = (self.prior_group, group)
			&& group < prior
		{
			return Err(Error::ProtocolViolation);
		}
		if let Some(key) = group {
			self.prior_group = Some(key);
		}
		self.marked = None;

		// A datagram is never a stream track's, so a FETCH stream has no group to rebuild.
		if object.datagram {
			tracing::debug!(?group, "a datagram group is not fetchable");
			return Err(Error::Stream(crate::StreamError::NotFound));
		}

		let raw = bytes::Bytes::from(object.properties.unwrap_or_default());
		let decoded = super::object::read(&raw, self.version)?;
		let expected = self
			.head
			.as_ref()
			.filter(|(key, _, _)| group.is_none_or(|group| group == *key))
			.map(|(_, next, _)| *next)
			.or_else(|| {
				self.skipped
					.filter(|(key, _)| group.is_none_or(|group| group == *key))
					.map(|(_, next)| next)
			})
			.unwrap_or(0);
		let id = match (object.group.is_some(), object.object) {
			(true, Some(id)) => id,
			(false, Some(delta)) => expected
				.checked_sub(1)
				.and_then(|prior| prior.checked_add(delta))
				.and_then(|id| id.checked_add(ietf::FetchObject::object_delta_bias(self.version)))
				.ok_or(Error::ProtocolViolation)?,
			(false, None) => expected,
			_ => return Err(Error::ProtocolViolation),
		};
		if id < expected {
			return Err(Error::ProtocolViolation);
		}
		if !self.timing.is_some() && id > expected && decoded.gap.is_none_or(|gap| gap < id - expected) {
			return Err(Error::Stream(crate::StreamError::NotSupported));
		}
		let current = self
			.head
			.as_ref()
			.map(|(key, _, _)| *key)
			.or_else(|| self.skipped.map(|(key, _)| key));
		if current.is_some() && group.is_some_and(|group| Some(group) != current) && !self.multiple {
			return Err(Error::Stream(crate::StreamError::NotSupported));
		}
		if current.is_none() || group.is_some_and(|group| Some(group) != current) {
			if let Some((_, _, producer)) = self.head.take() {
				finish_group(producer)?;
			}
			self.skipped = None;
			let key = group.ok_or(Error::ProtocolViolation)?;
			self.account(track, key, false);
			self.owed.start = self.owed.start.max(key.saturating_add(1));
			if !open_fill_group(track, &mut self.head, key)? {
				// Widening a range can fill groups the copy already owns. Drain their
				// objects without replacing their producer or cutting the rest of the fill.
				if !self.multiple {
					return Err(Error::Duplicate);
				}
				self.skipped = Some((key, 0));
			}
		}
		if self.skipped.is_some() {
			return Ok(FillStep::Skip(SkipPayload::new(), id));
		}

		let (_, next, producer) = self.head.as_mut().expect("the head was created above");
		if *next == 0
			&& let Some(mut wire) = producer.wire()
		{
			wire.first_id = id;
			producer.set_wire(wire)?;
		}
		let timing = self.timing;
		let first = *next == 0;
		Ok(FillStep::Payload(
			FetchPayloadRecv::new(FetchPayload {
				decoded,
				timing,
				id,
				first,
			}),
			id,
		))
	}
}

impl Subscriber {
	/// Serve a whole fill with one FETCH, as [`ServeFill`] serves each run.
	#[cfg(test)]
	async fn run_group_fetch(
		self,
		broadcast: Path,
		name: String,
		fill: track::FillGroups,
		timescale: Option<Timescale>,
	) {
		let run = fill.start().group..fill.end();
		let timing = timescale;
		let mut fetch = FetchRun::new(
			self,
			broadcast,
			name,
			std::sync::Arc::new(fill),
			run,
			Later::Known(timing),
			None,
		);
		kio::wait(|waiter| fetch.poll(waiter)).await
	}
}

/// Serves a fill a run at a time, newest run first for a descending reader, until it is
/// answered or nobody waits on it. Each run is one FETCH, except that the source's live
/// group always goes alone: a run including the group its source is still writing would
/// hold the earlier groups until it finishes, or be cut short at the Largest Object by a
/// publisher following draft-22 section 9.11. So does a group a reader asked for alone,
/// which a publisher that refuses wider runs still serves, and each piece of a run that
/// declared skips part, since ours refuses a run it lost any group of.
///
/// `heading` is the subscription's own fill, when it may be bringing a joined group's
/// head. That group waits for it instead: a FETCH racing it can cache the group first,
/// and then the tail stream, which is what ends the group for live readers, is refused
/// as a duplicate. The cache answers the group once the head lands, and a fill that
/// settles without one leaves it to a FETCH. Only that group waits, and only while a
/// reader still wants it.
struct ServeFill {
	this: Subscriber,
	/// Counts the fill from when it is queued, before its first poll.
	_working: crate::session::Working,
	broadcast: Path,
	name: String,
	fill: std::sync::Arc<track::FillGroups>,
	timing: Later<Option<Timescale>>,
	heading: Option<Heading>,
	/// Told what each FETCH_OK says of the track while the track is still being learned.
	fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	/// The run fetched last, which coming back means it went unanswered.
	last: Option<std::ops::Range<u64>>,
	step: ServeStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
enum ServeStep {
	/// Picking the next run.
	Next,
	/// Waiting for the subscription's own fill to bring the head of a group in `run`.
	Head { run: std::ops::Range<u64>, head: Head },
	/// Fetching a run.
	Fetch(FetchRun),
}

impl ServeFill {
	fn new(
		this: Subscriber,
		broadcast: Path,
		name: String,
		fill: track::FillGroups,
		timing: Later<Option<Timescale>>,
		heading: Option<Heading>,
		fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	) -> Self {
		Self {
			_working: this.session.work().start(),
			this,
			broadcast,
			name,
			fill: std::sync::Arc::new(fill),
			timing,
			heading,
			fetched,
			last: None,
			step: ServeStep::Next,
		}
	}
}

impl kio::Task for ServeFill {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.step {
				ServeStep::Next => {
					let fill = &self.fill;
					let state = &self.this.state;
					// The groups around a pending head go first, so it holds back only its own group.
					let pending = match self.heading.as_ref().and_then(|heading| heading.pending(state)) {
						Some(Head::Group(group)) => fill.next_run_except(group),
						_ => None,
					};
					let Some(run) = pending.or_else(|| fill.next_run()) else {
						return Poll::Ready(());
					};
					let mut run = match fill.live_group() {
						Some(live) => first_piece(run, live, fill.order()),
						None => run,
					};
					// A group a reader asked for alone goes alone too: a publisher may refuse a run
					// spanning groups whole, as ours do, which would fail a request it serves.
					if run.end - run.start > 1
						&& let Some(key) = fill.first_alone(run.clone())
					{
						run = first_piece(run, key, fill.order());
					}
					// So does each piece a skip parts: a publisher that lost any group refuses the rest with it.
					let skips = fill.skipped(run.clone());
					let mut pieces = skips.gaps(&run);
					if let Some(piece) = match fill.order() {
						track::Order::Ascending => pieces.next(),
						track::Order::Descending => pieces.last(),
					} {
						run = piece;
					}
					if let Some(heading) = &self.heading
						&& let Some(head) = heading.pending(state)
					{
						if let Head::Group(group) = head {
							run = first_piece(run, group, fill.order());
						}
						if head.overlaps(&run) {
							self.step = ServeStep::Head { run, head };
							continue;
						}
					}
					// Every fetch answers its run, so the same one coming back is a bug; ending the
					// fill names it dropped rather than fetching it forever.
					if self.last.as_ref() == Some(&run) {
						debug_assert!(false, "fill run {run:?} left unanswered");
						return Poll::Ready(());
					}
					self.last = Some(run.clone());
					self.step = ServeStep::Fetch(FetchRun::new(
						self.this.clone(),
						self.broadcast.clone(),
						self.name.clone(),
						fill.clone(),
						run,
						self.timing.clone(),
						self.fetched.clone(),
					));
				}
				ServeStep::Head { run, head } => {
					let heading = self.heading.as_ref().expect("only a heading fill waits on its head");
					let waited = ready!(match self.fill.poll_aborted(waiter) {
						Poll::Ready(err) => Poll::Ready(Err(err)),
						Poll::Pending if self.fill.poll_unwanted_groups(run.clone(), waiter).is_ready() => {
							Poll::Ready(Ok(()))
						}
						Poll::Pending => heading.poll_changed(&self.this.state, *head, waiter).map(Ok),
					});
					if let Err(err) = waited {
						self.fill.reject_groups(run.clone(), err);
					}
					self.step = ServeStep::Next;
				}
				ServeStep::Fetch(fetch) => {
					ready!(fetch.poll(waiter));
					if fetch.spared {
						self.last = None;
					}
					self.step = ServeStep::Next;
				}
			}
		}
	}
}

/// Why a FETCH_OK's end cannot be taken.
enum AnswerEnd {
	/// The End Object cannot be made exclusive.
	Overflow,
	/// The end, made exclusive, lies outside what the FETCH asked for.
	Outside(ietf::Location),
}

/// Fetches a run of groups from the publisher to fill cache misses, with one standalone
/// (or draft-22 filtered) FETCH for this subscription's track. It asks from the frame the
/// reader wants in the first group through the end of the last, so a publisher that
/// evicted a prefix can still answer.
///
/// FETCH_OK settles what the answer covers before any group is accepted, so a refusal
/// reaches every waiting reader as the publisher's own error. The objects arrive on a
/// fetch stream, which [`RecvFill`] routes to [`RecvGroupFetch`].
struct FetchRun {
	this: Subscriber,
	broadcast: Path,
	name: String,
	fill: std::sync::Arc<track::FillGroups>,
	run: std::ops::Range<u64>,
	timing: Later<Option<Timescale>>,
	/// Told what this run's FETCH_OK says of the track while the track is still being learned.
	fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	validity: crate::model::broadcast::RequestValidity,
	/// The run's last group.
	last: u64,
	/// The frame the reader wants in the run's first group.
	start: u64,
	draft20: bool,
	messages: super::request_stream::Messages,
	/// Where FETCH_OK hands the run to its fetch stream.
	slot: kio::Producer<GroupFetch>,
	step: FetchRunStep,
	/// A refusal of the run left a group a reader asked for alone owed, so the run may come
	/// back once that reader leaves, without being a run left unanswered.
	spared: bool,
}

/// The FETCH on its request stream, registered under its ID.
struct FetchRequest {
	stream: Stream<Transport, Version>,
	/// Registered before the FETCH goes out, since its stream can overtake FETCH_OK.
	registered: GroupFetchEntry,
}

enum FetchRunStep {
	/// Opening the request stream.
	Open(crate::transport::open::Open),
	/// Waiting for FETCH_OK, flushing the FETCH meanwhile.
	Answer(FetchRequest),
	/// Waiting for the timescale the objects are stamped in.
	Timescale(FetchRequest, ietf::FetchOk),
	/// Keeping the request open until its data stream finishes or every reader leaves.
	Receive {
		req: FetchRequest,
		covered: std::ops::Range<u64>,
		/// Whether the request stream may still carry a reset.
		listening: bool,
	},
	/// Finishing the request stream, still registered until it closes.
	Close {
		close: StreamClose,
		_registered: GroupFetchEntry,
	},
	/// Over: polled no more.
	Done,
}

impl FetchRun {
	fn new(
		this: Subscriber,
		broadcast: Path,
		name: String,
		fill: std::sync::Arc<track::FillGroups>,
		run: std::ops::Range<u64>,
		timing: Later<Option<Timescale>>,
		fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	) -> Self {
		// On timed tracks with moq-timestamp Object IDs, `fill.frame_start` is a frame ordinal,
		// not a wire Object ID, so fetch from Object ID 0 and let the group position by ordinal.
		let start = match !matches!(timing.peek(), Some(Ok(None))) {
			true => 0,
			false => fill.frame_start(run.start),
		};
		Self {
			validity: this.validity.start(),
			last: run.end - 1,
			start,
			draft20: Filter::is_draft20(this.version),
			messages: super::request_stream::Messages::new(this.session.clone()),
			this,
			broadcast,
			name,
			fill,
			run,
			timing,
			fetched,
			slot: kio::Producer::new(GroupFetch::Pending),
			step: FetchRunStep::Open(Default::default()),
			spared: false,
		}
	}

	/// Refuse what the run still owes, and cancel the request.
	fn cancel(&self, req: FetchRequest, err: Error) -> FetchRunStep {
		self.fill.reject_groups(self.run.clone(), err);
		let FetchRequest { stream, registered } = req;
		drop(registered);
		Subscriber::cancel_group_fetch(stream);
		FetchRunStep::Done
	}

	/// The publisher refused the run as asked. That says nothing of a group a reader asked for
	/// alone, which a publisher refusing a wider run may still serve: it stays owed, and goes
	/// out alone next.
	fn refused(&mut self, req: FetchRequest, err: Error) -> FetchRunStep {
		self.spared = self.fill.reject_run(self.run.clone(), err);
		Self::close(req)
	}

	/// Refuse `groups`, then finish the request stream.
	fn refuse(&self, req: FetchRequest, groups: std::ops::Range<u64>, err: Error) -> FetchRunStep {
		self.fill.reject_groups(groups, err);
		Self::close(req)
	}

	/// Finish the request stream.
	fn close(req: FetchRequest) -> FetchRunStep {
		FetchRunStep::Close {
			close: StreamClose::new(req.stream),
			_registered: req.registered,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			self.step = match std::mem::replace(&mut self.step, FetchRunStep::Done) {
				FetchRunStep::Open(mut open) => match self.open(waiter, &mut open) {
					Poll::Ready(step) => step,
					Poll::Pending => {
						self.step = FetchRunStep::Open(open);
						return Poll::Pending;
					}
				},
				FetchRunStep::Answer(mut req) => match self.poll_answer(waiter, &mut req) {
					// An answer ending where it cannot fails at once: it needs no timing to judge,
					// and it describes no track.
					Poll::Ready(SetupResponse::Response(Ok(ok))) => match self.answer_end(&ok) {
						Err(bad) => self.bad_answer(req, bad),
						Ok(_) => {
							if let Some(fetched) = &self.fetched {
								fetched.resolve(Ok(ietf::TrackStatusOk {
									largest: ok.largest,
									properties: ok.properties.clone(),
								}));
							}
							FetchRunStep::Timescale(req, ok)
						}
					},
					Poll::Ready(SetupResponse::Cancelled(err)) => self.cancel(req, err),
					Poll::Ready(SetupResponse::Response(Err(err))) => {
						tracing::debug!(%err, groups = ?self.run, "group fetch refused");
						self.refused(req, err)
					}
					Poll::Pending => {
						self.step = FetchRunStep::Answer(req);
						return Poll::Pending;
					}
				},
				FetchRunStep::Timescale(req, ok) => match self.poll_timescale(waiter) {
					Poll::Ready(Ok(timescale)) => self.answered(req, ok, timescale),
					Poll::Ready(Err(err)) => self.cancel(req, err),
					Poll::Pending => {
						self.step = FetchRunStep::Timescale(req, ok);
						return Poll::Pending;
					}
				},
				FetchRunStep::Receive {
					mut req,
					covered,
					mut listening,
				} => match self.poll_receive(waiter, &mut req, &covered, &mut listening) {
					Poll::Ready(received) => self.received(req, covered, received),
					Poll::Pending => {
						self.step = FetchRunStep::Receive {
							req,
							covered,
							listening,
						};
						return Poll::Pending;
					}
				},
				FetchRunStep::Close { mut close, _registered } => match close.poll(waiter) {
					Poll::Ready(_) => FetchRunStep::Done,
					Poll::Pending => {
						self.step = FetchRunStep::Close { close, _registered };
						return Poll::Pending;
					}
				},
				FetchRunStep::Done => return Poll::Ready(()),
			};
		}
	}

	/// Open the request stream and write the FETCH, or refuse the run when it cannot go out.
	fn open(&mut self, waiter: &kio::Waiter, open: &mut crate::transport::open::Open) -> Poll<FetchRunStep> {
		// The owning subscribe/linger loop enforces its admitted gate, including a
		// token-authorized announce outside the session scope. Its abort ends this job.
		// The fill is already owned by waiting readers; credit backpressures it until
		// their demand leaves instead of refusing accepted work.
		let opened = if let Err(err) = self.validity.check(waiter) {
			Err(err)
		} else if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			Err(err)
		} else if self.fill.poll_unwanted_groups(self.run.clone(), waiter).is_ready() {
			Err(Error::Stream(crate::StreamError::Cancel))
		} else if let Poll::Ready(Err(err)) = self.timing.poll(waiter) {
			// A TRACK_STATUS sent alongside that failed fails the fetch.
			Err(err)
		} else {
			ready!(Stream::poll_open(&self.this.session, open, self.this.version, waiter))
		};
		let mut stream = match opened {
			Ok(stream) => stream.with_stats(self.this.origin.stats()),
			Err(err) => {
				self.fill.reject_groups(self.run.clone(), err);
				return Poll::Ready(FetchRunStep::Done);
			}
		};
		let fetch_id = self.this.control.next_request_id();
		let registered = GroupFetchEntry::new(&self.this.state, fetch_id, self.slot.clone());

		let namespace = self.broadcast.clone();
		let track = self.name.as_str().into();
		let from = ietf::Location {
			group: self.run.start,
			object: self.start,
		};
		let fetch_type = match self.draft20 {
			// No End Object includes the whole End Group.
			true => FetchType::Filtered {
				namespace,
				track,
				filter: Filter::Absolute {
					start: from,
					end: Some(ietf::EndLocation {
						group: self.last,
						object: None,
					}),
				},
			},
			// An End Object of 0 is the whole End Group.
			false => FetchType::Standalone {
				namespace,
				track,
				start: from,
				end: ietf::Location {
					group: self.last,
					object: 0,
				},
			},
		};
		// Flushed while waiting for the answer, so the terminals below still end a
		// request the peer's send window holds back.
		let written = stream.writer.buffer_message(
			ietf::Fetch::ID,
			&ietf::Fetch {
				authorization_token: self.this.credential().0,
				request_id: fetch_id,
				subscriber_priority: super::priority::to_wire(self.fill.priority()),
				group_order: GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				// The copy learns the track from SUBSCRIBE_OK or TRACK_STATUS_OK, so a
				// FETCH_OK repeating it is waste, except that only its TIMESCALE opts the
				// answer into the timestamps a timed copy needs. A FETCH sent alongside
				// TRACK_STATUS cannot know yet, so it asks.
				properties_wanted: match self.timing.peek() {
					Some(Ok(timing)) => timing.is_some(),
					_ => true,
				},
			},
		);
		let req = FetchRequest { stream, registered };
		Poll::Ready(match written {
			Ok(()) => FetchRunStep::Answer(req),
			Err(err) => {
				tracing::debug!(%err, groups = ?self.run, "group fetch refused");
				self.refuse(req, self.run.clone(), err)
			}
		})
	}

	/// FETCH_OK or the refusal, or the local terminal that ended the wait for it.
	fn poll_answer(&mut self, waiter: &kio::Waiter, req: &mut FetchRequest) -> Poll<SetupResponse<ietf::FetchOk>> {
		let stream = &mut req.stream;
		let response = match stream.writer.poll_flush(waiter) {
			Poll::Ready(Ok(())) => self
				.this
				.poll_read_fetch_response(&mut stream.reader, &mut self.messages, waiter),
			Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
			Poll::Pending => Poll::Pending,
		};
		Poll::Ready(if let Poll::Ready(Err(err)) = response {
			SetupResponse::Response(Err(err))
		} else if let Err(err) = self.validity.check(waiter) {
			SetupResponse::Cancelled(err)
		} else if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			SetupResponse::Cancelled(err)
		} else if let Poll::Ready(Err(err)) = self.timing.poll(waiter) {
			SetupResponse::Cancelled(err)
		} else if let Poll::Ready(res) = response {
			SetupResponse::Response(res)
		} else if self.fill.poll_unwanted_groups(self.run.clone(), waiter).is_ready() {
			SetupResponse::Cancelled(Error::Stream(crate::StreamError::Cancel))
		} else {
			return Poll::Pending;
		})
	}

	/// The timescale the objects are stamped in, or why the fetch ends without it.
	fn poll_timescale(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Timescale>, Error>> {
		// The objects are stamped in the track's timescale, which the TRACK_STATUS sent
		// alongside may still owe: they wait unread in their stream until it lands, or a
		// refused one learns it from this or another FETCH_OK, and its failure fails the fetch.
		Poll::Ready(if let Err(err) = self.validity.check(waiter) {
			Err(err)
		} else if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			Err(err)
		} else if let Poll::Ready(res) = self.timing.poll(waiter) {
			res
		} else if self.fill.poll_unwanted_groups(self.run.clone(), waiter).is_ready() {
			Err(Error::Stream(crate::StreamError::Cancel))
		} else {
			return Poll::Pending;
		})
	}

	/// Ready once the run is done with: its fetch stream finished, every reader left, or
	/// the request reset. Says why the request reset, if it did, and whether the run was
	/// abandoned.
	fn poll_receive(
		&mut self,
		waiter: &kio::Waiter,
		req: &mut FetchRequest,
		covered: &std::ops::Range<u64>,
		listening: &mut bool,
	) -> Poll<Received> {
		let slot = &self.slot;
		// A publisher that fails after FETCH_OK resets the request instead and owes no
		// fetch stream, so the groups it left waiting are refused. A FIN is not that:
		// the fetch stream can trail it.
		if *listening {
			match self.messages.poll_end(&mut req.stream.reader, waiter) {
				Poll::Ready(Err(err)) => {
					return Poll::Ready(Received {
						reset: Some(err),
						abandoned: false,
					});
				}
				Poll::Ready(Ok(())) => *listening = false,
				Poll::Pending => {}
			}
		}
		if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			// Completed history stays cached. Only this FETCH's unfinished group is
			// ours to abort; closing a track never cascades into cached siblings.
			let state = slot.read();
			if let GroupFetch::Receiving(Some(group)) = &*state {
				group.abort_open(err.clone());
			}
			return Poll::Ready(Received {
				reset: Some(err),
				abandoned: !matches!(*state, GroupFetch::Done),
			});
		}

		let unwanted = self.fill.poll_unwanted_groups(covered.clone(), waiter).is_ready();
		let mut abandoned = false;
		let _ = ready!(slot.poll(waiter, |state| match &**state {
			GroupFetch::Done => Poll::Ready(()),
			GroupFetch::Receiving(Some(group))
				if unwanted
					&& group.poll_unwanted(waiter).is_ready()
					&& group.abort_unwanted(Error::Stream(crate::StreamError::Cancel)) =>
			{
				abandoned = true;
				Poll::Ready(())
			}
			GroupFetch::Ready(_) | GroupFetch::Receiving(None) if unwanted => {
				abandoned = true;
				Poll::Ready(())
			}
			_ => Poll::Pending,
		}));
		Poll::Ready(Received { reset: None, abandoned })
	}

	/// End the request once the run is done with.
	fn received(&self, req: FetchRequest, covered: std::ops::Range<u64>, received: Received) -> FetchRunStep {
		let Received { reset, abandoned } = received;
		if abandoned {
			if let Ok(mut state) = self.slot.write()
				&& !matches!(*state, GroupFetch::Done)
			{
				*state = GroupFetch::Cancelled;
			}
			// A closed track answers what the run still owes with its abort, so the fill
			// is not asked for the same run again; groups nobody reads are owed nothing.
			if let Some(err) = reset {
				self.fill.reject_groups(covered, err);
			}
			let FetchRequest { stream, registered } = req;
			drop(registered);
			Subscriber::cancel_group_fetch(stream);
			return FetchRunStep::Done;
		}
		// A run already being written is the fetch stream's to settle; one still waiting
		// for its stream is lost.
		if let Some(err) = reset
			&& let Ok(mut state) = self.slot.write()
			&& matches!(*state, GroupFetch::Ready(_))
		{
			*state = GroupFetch::Done;
			self.fill.reject_groups(covered, err);
		}
		Self::close(req)
	}

	/// Where FETCH_OK says the answer ends, and whether that is the end this FETCH asked for
	/// rather than one the peer named.
	fn answer_end(&self, ok: &ietf::FetchOk) -> Result<(ietf::Location, bool), AnswerEnd> {
		// Draft-23 has no End Location: the answer ends at its LARGEST_OBJECT, inclusive like
		// draft-22's End Location, or without one at the end this FETCH asked for, the whole
		// of its last group (section 3.2).
		let requested = ietf::FetchOk::id(self.this.version) != ietf::FetchOk::ID && ok.largest.is_none();
		// Draft-22's End Location is inclusive; older drafts spell a bounded object one past it.
		let mut end = ok.end_location;
		if self.draft20 && !requested {
			end.object = end.object.checked_add(1).ok_or(AnswerEnd::Overflow)?;
		}
		// Draft-22's answer ends at or after its start and never past the requested end, which
		// a publisher following section 9.11 cuts at the Largest Object.
		if self.draft20
			&& !requested
			&& (end.group < self.run.start
				|| end.group > self.last
				|| (end.group == self.run.start && end.object <= self.start))
		{
			return Err(AnswerEnd::Outside(end));
		}
		Ok((end, requested))
	}

	/// End a request whose FETCH_OK ends where it cannot: the run's groups fail with a
	/// protocol violation, and an end outside the request closes the session.
	fn bad_answer(&self, req: FetchRequest, bad: AnswerEnd) -> FetchRunStep {
		let run = self.run.clone();
		match bad {
			AnswerEnd::Overflow => self.refuse(req, run, Error::ProtocolViolation),
			AnswerEnd::Outside(end) => {
				let err = Error::ProtocolViolation;
				tracing::warn!(groups = ?run, ?end, "FETCH_OK's End Location is outside the requested range");
				self.this.session.clone().close(
					super::error::to_session_code(&SessionError::from(&err)),
					err.to_string().as_ref(),
				);
				self.fill.reject_groups(run, err);
				FetchRunStep::Done
			}
		}
	}

	/// Settle what FETCH_OK covers and hand the run to its fetch stream, or end the request
	/// when the answer covers nothing it can take.
	fn answered(&self, req: FetchRequest, ok: ietf::FetchOk, timing: Option<Timescale>) -> FetchRunStep {
		let (run, last, start) = (self.run.clone(), self.last, self.start);
		// Validated as it arrived, before accepting a group or letting End of Track mark where
		// the track ends.
		let (end, requested) = match self.answer_end(&ok) {
			Ok(end) => end,
			Err(bad) => return self.bad_answer(req, bad),
		};

		// Before draft-20, Object 0 covers the whole named group (draft-18 section 10.13), which
		// may fall short of the last one asked for. Legacy answers one group past the last still
		// pass the exclusive comparison below.
		let whole = requested || (!self.draft20 && end.object == 0 && (run.start..=last).contains(&end.group));

		// The publisher knows where the track ends, which a range FETCH downstream needs.
		if ok.end_of_track {
			let Some(final_key) = end.group.checked_add(u64::from(whole || end.object > 0)) else {
				return self.refuse(req, run, Error::ProtocolViolation);
			};
			self.fill.finish_track_at(final_key);
		}

		// Before draft-22, an empty answer opens no fetch stream at all.
		if !whole && (end.group, end.object) <= (run.start, start) {
			return self.refuse(req, run, Error::Stream(crate::StreamError::NotFound));
		}

		// The groups the answer covers: whole up to the End Location's group, and that one up
		// to its exclusive object bound. An end past the last group asked for covers it whole.
		let (covered, bound) = match end.object {
			_ if requested || end.group > last => (last, None),
			_ if whole => (end.group, None),
			object => (end.group, Some(object)),
		};
		// A publisher may stop at the Largest Object, so the groups past it are not answered.
		// They are refused for now rather than named dropped: they may still be written.
		if covered < last {
			self.fill
				.reject_groups(covered + 1..run.end, Error::Stream(crate::StreamError::NotFound));
		}

		if let Ok(mut state) = self.slot.write() {
			*state = GroupFetch::Ready(RangeFetch {
				fill: self.fill.clone(),
				timing,
				first: run.start,
				last: covered,
				start,
				end: bound,
				require_group_end: ok.largest.is_some_and(|largest| largest.group == covered),
			});
		}

		// Keep the request open until its data stream finishes or every reader leaves.
		FetchRunStep::Receive {
			req,
			covered: run.start..covered + 1,
			listening: true,
		}
	}
}

/// How a [`FetchRun`]'s run was done with.
struct Received {
	/// Why the request reset, if it did.
	reset: Option<Error>,
	/// Nobody reads the run any more, so the request is cancelled.
	abandoned: bool,
}

/// A stream finishing: its writer waits for the peer to acknowledge the FIN, as
/// [`Writer::close`] does, while its reader is held until then.
struct StreamClose {
	_reader: Reader<crate::transport::boxed::RecvStream, Version>,
	closing: Option<Result<crate::coding::Closing<crate::transport::boxed::SendStream, Version>, Error>>,
}

impl StreamClose {
	fn new(stream: Stream<Transport, Version>) -> Self {
		let Stream { writer, reader } = stream;
		Self {
			_reader: reader,
			closing: Some(writer.closing()),
		}
	}

	/// Ready with how the close went.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = match self.closing.as_mut().expect("polled after completion") {
			Ok(closing) => ready!(closing.poll(waiter)),
			Err(_) => self.closing.take().expect("checked above").map(drop),
		};
		self.closing = None;
		Poll::Ready(res)
	}
}

impl Subscriber {
	/// Cancel a FETCH using the negotiated draft's existing cancellation signal.
	fn cancel_group_fetch(stream: Stream<Transport, Version>) {
		let Stream { mut reader, writer } = stream;
		reader.abort(&Error::Stream(crate::StreamError::Cancel));
		writer.abort(&Error::Stream(crate::StreamError::Cancel))
	}

	/// The answer to a FETCH: FETCH_OK, or the publisher's refusal as an error.
	fn poll_read_fetch_response(
		&self,
		reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<Result<ietf::FetchOk, Error>> {
		let super::request_stream::Framed(type_id, body) = ready!(messages.poll_message(reader, waiter))?;
		let mut data = body.decoder(self.version);

		Poll::Ready(match type_id {
			// FETCH_OK through draft-22, REQUEST_OK from draft-23 on; each refuses the other's.
			id if id == ietf::FetchOk::id(self.version) => Ok(ietf::FetchOk::decode_msg(&mut data, self.version)?),
			ietf::RequestError::ID => {
				let msg = ietf::RequestError::decode_msg(&mut data, self.version)?;
				Err(request::from_code(msg.error_code, request::Kind::Fetch, self.version))
			}
			_ => Err(Error::UnexpectedMessage),
		})
	}

	/// Write a FETCH's objects into the groups of the run it answers.
	#[cfg(test)]
	async fn recv_group_fetch(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		slot: kio::Producer<GroupFetch>,
	) -> Result<(), Error> {
		let mut recv = RecvGroupFetch::new(self.version, slot);
		kio::wait(|waiter| recv.poll(waiter, stream)).await
	}
}

/// Writes a FETCH's objects into the groups of the run it answers.
struct RecvGroupFetch {
	slot: kio::Producer<GroupFetch>,
	version: Version,
	state: RecvGroupFetchState,
}

#[kio::machine(self.state: RecvGroupFetchState)]
impl RecvGroupFetch {
	fn new(version: Version, slot: kio::Producer<GroupFetch>) -> Self {
		Self {
			slot,
			version,
			state: RecvGroupFetchState::Start,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Poll<Result<(), Error>> {
		// FETCH_OK can trail its own fetch stream. Taking the run in the same step is what
		// refuses a second stream for one request.
		let taken = wait!(Take => match self.slot.poll(waiter, |state| match &**state {
			GroupFetch::Pending => Poll::Pending,
			_ => Poll::Ready(()),
		}) {
			Poll::Ready(Ok(mut state)) => Poll::Ready(match std::mem::replace(&mut *state, GroupFetch::Receiving(None)) {
				GroupFetch::Ready(fetch) => Ok(fetch),
				GroupFetch::Cancelled => {
					*state = GroupFetch::Cancelled;
					Err(Error::Stream(crate::StreamError::Cancel))
				}
				other => {
					*state = other;
					Err(Error::Stream(crate::StreamError::NotSupported))
				}
			}),
			Poll::Ready(Err(_)) => Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			Poll::Pending => {
				// The FETCH_OK may need the credit of whatever this stream leaves unread.
				stream.park();
				Poll::Pending
			}
		});
		let mut writer: RangeWriter = RangeWriter::new(taken?, self.slot.clone());
		let objects: GroupFetchObjects = GroupFetchObjects::new(self.version);

		let res: Result<(), Error> = wait!(Receive => match objects.poll(waiter, stream, writer) {
			Poll::Ready(res) => Poll::Ready(res),
			// The request gave up on the run, or the group being written was aborted under
			// it, as by eviction while the stream stalls: the rest of the run is refused
			// rather than left waiting on a stream that may never resume.
			Poll::Pending => {
				let mut aborted = Error::Stream(crate::StreamError::Cancel);
				self.slot
					.poll(waiter, |state| match &**state {
						GroupFetch::Cancelled => Poll::Ready(()),
						GroupFetch::Receiving(Some(group)) => group.poll_aborted(waiter).map(|err| aborted = err),
						_ => Poll::Pending,
					})
					.map(|_| Err(aborted))
			}
		});

		// Completion and abandonment share the slot lock, so a complete group is never
		// aborted between finishing it and publishing Done to the request handler.
		let mut state = self.slot.write().ok();
		let res = writer.settle(res, stream.evicted());
		if let Some(state) = state.as_mut() {
			**state = GroupFetch::Done;
		}
		// The writer's own handle on the slot goes only once the lock does.
		drop(state);
		drop(writer);
		Poll::Ready(res)
	}
}

/// Decodes a FETCH's objects into the groups of its run, preserving marked gaps and their
/// properties, never past FETCH_OK's End Location. A group's objects end where the next
/// group's begin, since a FETCH carries every object of its range in order.
struct GroupFetchObjects {
	version: Version,
	/// The next Object ID expected in the current group.
	next: u64,
	prior_group: Option<u64>,
	first: bool,
	/// GROUP_FIN or draft-23's End of Group or End of Track forbids further objects
	/// in this group, even when another copy won the cache race.
	ended: bool,
	/// The object whose payload is being read: its group, its Object ID, and where it goes.
	payload: Option<(u64, u64, FetchPayloadRead)>,
	/// Charged an entry at a time, so a stream of ready entries still yields.
	budget: kio::coop::Budget,
}

/// Where a fetch object's payload goes.
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
enum FetchPayloadRead {
	Write(FetchPayloadRecv),
	/// Cached already, or a datagram: read past it.
	Skip(SkipPayload),
	/// A duplicate group's marker still proves the wire group ended.
	CachedFin,
}

impl GroupFetchObjects {
	fn new(version: Version) -> Self {
		Self {
			version,
			next: 0,
			prior_group: None,
			first: true,
			ended: false,
			payload: None,
			budget: kio::coop::Budget::new(32),
		}
	}

	/// Take an End of Range, its IDs as the wire spells them: the Locations from the prior
	/// entry through it are missing.
	fn end_range(&mut self, writer: &mut RangeWriter, nonexistent: bool, group: u64, object: u64) -> Result<(), Error> {
		let (group, at) = resolve_range(self.version, self.prior_group, self.next, group, object)?;
		if std::mem::take(&mut self.ended) && writer.key() == Some(group) {
			tracing::warn!("an End of Range continues a group past its End of Group");
			return Err(Error::ProtocolViolation);
		}
		writer.end_range(group, at, nonexistent)?;
		self.prior_group = Some(group);
		self.next = at.checked_add(1).ok_or(Error::ProtocolViolation)?;
		// Nothing of the range's last Location carries over, so the next object names its
		// group, which is a later one: the range's own group took its last entry.
		self.first = true;
		Ok(())
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		writer: &mut RangeWriter,
	) -> Poll<Result<(), Error>> {
		let timing = writer.fetch.timing;
		loop {
			if let Some((key, id, payload)) = &mut self.payload {
				match payload {
					FetchPayloadRead::Write(recv) => {
						let producer = writer.producer().expect("the object's group is being written");
						ready!(recv.poll(waiter, stream, producer))?;
					}
					FetchPayloadRead::Skip(skip) => ready!(skip.poll(waiter, stream))?,
					FetchPayloadRead::CachedFin => {
						if ready!(stream.poll_varint(waiter))? != 0 {
							return Poll::Ready(Err(Error::MalformedTrack));
						}
					}
				}
				let (key, id) = (*key, *id);
				self.payload = None;
				self.next = id.checked_add(1).ok_or(Error::ProtocolViolation)?;
				if writer.bound(key).is_some_and(|end| self.next > end) {
					tracing::warn!(key, "a group fetch continued past FETCH_OK's End Location");
					return Poll::Ready(Err(Error::ProtocolViolation));
				}
			}

			ready!(self.budget.poll_yield(waiter));
			let object = match ready!(poll_fetch_object(stream, self.first, waiter))? {
				None => break,
				Some(Fetched::End { track }) => {
					// The publisher knows where the track ends, which a range FETCH downstream
					// needs. Draft-23 says so here rather than in FETCH_OK.
					if track && let Some(key) = self.prior_group {
						let final_key = key.checked_add(1).ok_or(Error::ProtocolViolation)?;
						writer.fetch.fill.finish_track_at(final_key);
					}
					// The group is whole now, so a stream that stalls or resets after this keeps it.
					writer.finish()?;
					self.ended = true;
					continue;
				}
				Some(Fetched::Range {
					nonexistent,
					group,
					object,
				}) => {
					self.end_range(writer, nonexistent, group, object)?;
					continue;
				}
				Some(Fetched::Object(object)) => object,
			};
			self.first = false;
			// Past an End of Group the prior Object ID is 2^64-1, so only an object that names
			// another group can follow (draft-23 section 11.4.2.2).
			if std::mem::take(&mut self.ended) && object.group.is_none() {
				tracing::warn!("a fetch object continues a group past its End of Group");
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			if !object.subgroup_ok && !object.datagram {
				tracing::warn!("subgroup ID is not supported, dropping group fetch");
				return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
			}

			let group = resolve_fetch_group(self.prior_group, object.group)?;
			if let Some(group) = group {
				self.prior_group = Some(group);
			}
			// The first object always names its group, so a later one leaving it out stays in it.
			let key = group.or(writer.key()).ok_or(Error::ProtocolViolation)?;
			if writer.key() != Some(key) {
				self.next = writer.open(key, object.datagram)?;
			} else if object.datagram {
				// A datagram group has one object, so it never shares one with a stream.
				return Poll::Ready(Err(Error::ProtocolViolation));
			}

			let next = self.next;
			let id = match (object.group.is_some(), object.object) {
				(true, Some(id)) => id,
				(false, Some(delta)) => next
					.checked_sub(1)
					.and_then(|prior| prior.checked_add(delta))
					.and_then(|id| id.checked_add(ietf::FetchObject::object_delta_bias(self.version)))
					.ok_or(Error::ProtocolViolation)?,
				(false, None) => next,
				_ => return Poll::Ready(Err(Error::ProtocolViolation)),
			};
			if id < next {
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			let raw = bytes::Bytes::from(object.properties.unwrap_or_default());
			let decoded = super::object::read(&raw, self.version)?;
			if !timing.is_some() && id > next && decoded.gap.is_none_or(|gap| gap < id - next) {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
			}
			if decoded.group_fin && writer.skip_frames > 0 {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
			}
			// The payload must validate before the next header or EOF can be read.
			self.ended = decoded.group_fin;
			let payload = if writer.skip_frames > 0 {
				writer.skip_frames -= 1;
				FetchPayloadRead::Skip(SkipPayload::new())
			} else {
				writer.retain(id)?;
				match writer.producer() {
					Some(_) => FetchPayloadRead::Write(FetchPayloadRecv::new(FetchPayload {
						decoded,
						timing,
						id,
						first: next == 0,
					})),
					None if decoded.group_fin => {
						if timing.is_none() || object.datagram || decoded.inflated.unwrap_or(0) != 0 {
							return Poll::Ready(Err(Error::MalformedTrack));
						}
						object_time(timing, key, id, decoded.tie.unwrap_or(0))?;
						FetchPayloadRead::CachedFin
					}
					None => FetchPayloadRead::Skip(SkipPayload::new()),
				}
			};
			self.payload = Some((key, id, payload));
		}

		// Largest Object may be in an open group. End of Group closes it immediately,
		// while GROUP_FIN waits for this stream boundary.
		if writer.fetch.require_group_end && writer.key() == Some(writer.fetch.last) && !self.ended {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
		}

		// End Location is the range covered, not the last object sent, on every draft
		// (draft-18 section 10.13, draft-22 section 9.11): objects missing before it do not
		// exist, as timestamp Object IDs skip ticks.
		Poll::Ready(Ok(()))
	}
}

/// Reads past one fetch object's payload, for a group this fetch does not write.
struct SkipPayload {
	/// The payload bytes left to read, once its length arrived.
	left: Option<u64>,
	budget: kio::coop::Budget,
	/// This pass's budget is spent, so a read still waiting does not spend another.
	passing: bool,
}

impl SkipPayload {
	fn new() -> Self {
		Self {
			left: None,
			budget: kio::coop::Budget::new(32),
			passing: false,
		}
	}

	/// A payload whose length was already read.
	fn sized(size: u64) -> Self {
		Self {
			left: Some(size),
			..Self::new()
		}
	}

	fn poll<R: crate::transport::poll::RecvStream + crate::coding::Pause>(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<R, Version>,
	) -> Poll<Result<(), Error>> {
		let mut left = match self.left {
			Some(left) => left,
			None => *self.left.insert(ready!(stream.poll_varint(waiter))?),
		};
		while left > 0 {
			if !self.passing {
				ready!(self.budget.poll_yield(waiter));
				self.passing = true;
			}
			let max = usize::try_from(left).unwrap_or(usize::MAX);
			let chunk = ready!(stream.poll_read_chunk(waiter, max))?.ok_or(Error::ProtocolViolation)?;
			self.passing = false;
			left -= chunk.len() as u64;
			self.left = Some(left);
		}
		Poll::Ready(Ok(()))
	}
}

struct FetchPayload {
	decoded: super::object::Decoded,
	timing: Option<Timescale>,
	id: u64,
	/// Whether this is the group's first object, which a draft-23 group starts at.
	first: bool,
}

/// Read one fetch object's length and payload into a group, after its header.
struct FetchPayloadRecv {
	payload: Option<FetchPayload>,
	state: FetchPayloadState,
}

#[kio::machine(self.state: FetchPayloadState)]
impl FetchPayloadRecv {
	fn new(payload: FetchPayload) -> Self {
		Self {
			payload: Some(payload),
			state: FetchPayloadState::Start,
		}
	}

	fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		producer: &mut crate::recv::Group,
	) -> Poll<Result<(), Error>> {
		let payload: FetchPayload = self.payload.take().expect("a machine starts once");
		producer.mark_gap(payload.id, payload.decoded.gap)?;
		let size = wait!(Size => stream.poll_varint(waiter))?;
		let FetchPayload {
			decoded,
			timing,
			id,
			first,
		} = payload;
		let timestamp = object_time(timing, producer.key, id, decoded.tie.unwrap_or(0))?;
		if decoded.group_fin {
			if size != 0 || timing.is_none() || decoded.inflated != producer.compressed().then_some(0) {
				return Poll::Ready(Err(Error::MalformedTrack));
			}
			return Poll::Ready(producer.handle().set_group_fin(
				timestamp.value(),
				crate::model::object::Fields {
					id,
					properties: decoded.properties,
				},
			));
		}
		// A timed group starts at its first object's time, so that object sits at the Group ID.
		if timing.is_some() && first && timestamp.value() != producer.key {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::TimestampMismatch)));
		}
		let plain = id == producer.frame_count() as u64 && decoded.properties.is_empty();
		let fields = (!plain).then(|| {
			std::sync::Arc::new(crate::model::object::Fields {
				id,
				properties: decoded.properties,
			})
		});
		let header: frame::Header = frame::Header {
			info: frame::Info { size, timestamp },
			fields,
			inflated: super::object::inflated(decoded.inflated, producer.compressed())?,
		};
		wait!(Admit => stream.poll_admit(waiter, producer, header))?;
		let mut frame: crate::frame::Producer = producer.create_object(header)?;
		let read: Result<(), Error> = wait!(Read => stream.poll_read_frame(waiter, frame));
		if let Err(err) = read {
			// The peer's reset unless the transport evicted the stream here.
			match stream.evicted() {
				true => frame.evict(),
				false => frame.abort_received(err.clone()),
			}
			return Poll::Ready(Err(err));
		}
		producer.restore(frame.finish()?);
		Poll::Ready(Ok(()))
	}
}

/// One Object header on a fetch stream, after version-specific decoding.
struct FetchedObject {
	group: Option<u64>,
	object: Option<u64>,
	/// A fetch may carry an Object published as a datagram. A datagram group is
	/// never cached, so it is never filled from a fetch.
	datagram: bool,
	subgroup_ok: bool,
	properties: Option<Vec<u8>>,
}

/// One entry on a fetch stream, as its readers act on it.
enum Fetched {
	Object(FetchedObject),
	/// An End of Range: every Location after the prior entry, through this one, is missing,
	/// proven never produced when `nonexistent`. The IDs are as the wire spells them, which
	/// from draft-23 is against the prior entry.
	Range {
		nonexistent: bool,
		group: u64,
		object: u64,
	},
	/// Draft-23's End of Group, or with `track` its End of Track: the prior Object is the
	/// last in its Group, or in the Track.
	End {
		track: bool,
	},
}

/// The next fetch object header, or `None` at stream end.
///
/// The `first` object on a stream has no prior to inherit from, so a field it leaves to
/// the prior object is a protocol violation, and so is an End of Group with no object
/// before it.
fn poll_fetch_object<R: crate::transport::poll::RecvStream>(
	stream: &mut Reader<R, Version>,
	first: bool,
	waiter: &kio::Waiter,
) -> Poll<Result<Option<Fetched>, Error>> {
	Poll::Ready(Ok(
		match ready!(stream.poll_decode_maybe::<ietf::FetchObject>(waiter))? {
			None => None,
			Some(ietf::FetchObject::EndOfRange { reason, group, object }) => Some(Fetched::Range {
				nonexistent: reason == ietf::FetchObject::END_OF_NON_EXISTENT_RANGE,
				group,
				object,
			}),
			Some(ietf::FetchObject::EndOfGroup { track }) => {
				if first {
					tracing::warn!("a fetch stream starts with an End of Group");
					return Poll::Ready(Err(Error::ProtocolViolation));
				}
				Some(Fetched::End { track })
			}
			Some(ietf::FetchObject::Object {
				subgroup,
				group,
				object,
				priority,
				properties,
			}) => {
				let inherits = group.is_none()
					|| object.is_none()
					|| priority.is_none()
					|| matches!(subgroup, ietf::FetchSubgroup::Prior | ietf::FetchSubgroup::PriorPlusOne);
				if first && inherits {
					tracing::warn!("the first fetch object refers to a prior object");
					return Poll::Ready(Err(Error::ProtocolViolation));
				}
				Some(Fetched::Object(FetchedObject {
					group,
					object,
					datagram: subgroup == ietf::FetchSubgroup::Datagram,
					subgroup_ok: matches!(
						subgroup,
						ietf::FetchSubgroup::Zero | ietf::FetchSubgroup::Prior | ietf::FetchSubgroup::Explicit(0)
					),
					properties,
				}))
			}
		},
	))
}

/// Absolute Group ID from a fetch object's Group ID field.
///
/// The first object is always absolute; later ones send a Group ID Delta, resolved here
/// in the ascending order this FETCH requested.
fn resolve_fetch_group(prior: Option<u64>, wire: Option<u64>) -> Result<Option<u64>, Error> {
	let Some(wire) = wire else {
		return Ok(None);
	};
	let Some(prior) = prior else {
		return Ok(Some(wire));
	};
	let step = wire
		.checked_add(1)
		.ok_or(Error::Stream(crate::StreamError::NotSupported))?;
	let group = prior
		.checked_add(step)
		.ok_or(Error::Stream(crate::StreamError::NotSupported))?;
	Ok(Some(group))
}

/// The absolute Location of an End of Range. Draft-23 spells it against the prior entry
/// (section 11.4.2.1), in group `prior` with Object ID `next` to follow; earlier drafts
/// spell it whole, as does the first entry of any stream.
fn resolve_range(
	version: Version,
	prior: Option<u64>,
	next: u64,
	group: u64,
	object: u64,
) -> Result<(u64, u64), Error> {
	match prior.filter(|_| ietf::FetchObject::has_group_end(version)) {
		Some(prior) => {
			let key = prior.checked_add(group).ok_or(Error::ProtocolViolation)?;
			let at = match group {
				0 => next.checked_add(object).ok_or(Error::ProtocolViolation)?,
				_ => object,
			};
			Ok((key, at))
		}
		None => Ok((group, object)),
	}
}

/// Open the fill's group at `key` as the head, or return false when the copy already holds it.
fn open_fill_group(
	track: &mut track::Producer,
	head: &mut Option<(u64, u64, crate::recv::Group)>,
	key: u64,
) -> Result<bool, Error> {
	let Some(producer) = track.claim_unopened(group::Info { start: key })? else {
		return Ok(false);
	};
	producer.set_wire(group::Wire {
		sparse: false,
		first_object: true,
		first_id: 0,
		extensions: true,
		has_end: true,
		hole: None,
		last: None,
	})?;
	*head = Some((key, 0, crate::recv::Group::new(producer)));
	Ok(true)
}

/// Ready once a finished subscription's data streams are accounted for: Stream Count of
/// their headers, and no fill outstanding. A tail parked on its head holds nothing open
/// itself, so the fill does until the head is claimed.
fn poll_settled(settle: &mut Settle, waiter: &kio::Waiter, fill: &kio::Producer<Fill>, count: u64) -> Poll<()> {
	// Read before the tail: Done is terminal, so the answer cannot go stale.
	let filled = !fill.read().outstanding();
	settle.poll(waiter, |tail, _| filled && count > 0 && tail.streams() >= count)
}

/// Ready once a data stream's subscription is gone: its copy aborted, or we stopped reading it
/// and left the copy to a rejoin.
fn poll_gone(track: &track::Producer, fill: &kio::Producer<Fill>, waiter: &kio::Waiter) -> Poll<Error> {
	if let Poll::Ready(err) = track.poll_aborted(waiter) {
		return Poll::Ready(err);
	}
	fill.poll(waiter, |fill| match **fill {
		Fill::Cancelled => Poll::Ready(()),
		_ => Poll::Pending,
	})
	.map(|_| Error::Stream(crate::StreamError::Cancel))
}

/// Ready once a join's head is in the copy, or none is coming.
fn poll_headed(fill: &kio::Producer<Fill>, waiter: &kio::Waiter) -> Poll<()> {
	let headed = fill.poll(waiter, |fill| match **fill {
		Fill::Requested | Fill::Serving(_) | Fill::Active => Poll::Pending,
		Fill::Ready { .. } | Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended => Poll::Ready(()),
	});
	match headed {
		Poll::Pending => Poll::Pending,
		Poll::Ready(_) => Poll::Ready(()),
	}
}

/// A subscription's own fill, which may still be bringing the head of the group it joined.
/// It is looked up on each read, since a widening replaces the fill with its own.
struct Heading {
	request_id: RequestId,
}

/// The group a subscription's fill may still bring a head for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
	/// A widening's fill awaits the answer that names its group, so it could be any.
	Unnamed,
	/// The group the subscription joined, whose head is on its way.
	Group(u64),
}

impl Head {
	fn overlaps(self, run: &std::ops::Range<u64>) -> bool {
		match self {
			Head::Unnamed => true,
			Head::Group(group) => run.contains(&group),
		}
	}
}

impl Heading {
	/// The group whose head the fill may still bring, or `None` once the head landed or
	/// none is coming.
	fn pending(&self, state: &Lock<crate::util::SendCell<State>>) -> Option<Head> {
		self.read(state, None)
	}

	/// Ready once [`Self::pending`] no longer answers `head`.
	fn poll_changed(&self, state: &Lock<crate::util::SendCell<State>>, head: Head, waiter: &kio::Waiter) -> Poll<()> {
		match self.read(state, Some(waiter)) == Some(head) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// [`Self::pending`], registering `waiter` on the fill read before reading it, so a change
	/// after the read still wakes it. The group only changes with the fill's state, and a
	/// widening cancels the fill it replaces, which wakes a waiter on that one.
	fn read(&self, state: &Lock<crate::util::SendCell<State>>, waiter: Option<&kio::Waiter>) -> Option<Head> {
		// The state lock first, as SUBSCRIBE_OK takes it to name the group and serve the fill.
		// Holding it across the read keeps a widening from swapping the fill in between.
		let state = state.lock();
		let held = state.subscribes.get(&self.request_id)?;
		if let Some(waiter) = waiter {
			let _ = held.fill.poll_ref(waiter, |_| Poll::<()>::Pending);
		}
		match *held.fill.read() {
			Fill::Requested => Some(Head::Unnamed),
			Fill::Serving(_) | Fill::Active => held.fill_largest.map(Head::Group),
			Fill::Ready { .. } | Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended => None,
		}
	}
}

/// The first piece of `run` in `order` once `group` is split off into a run of its own.
fn first_piece(run: std::ops::Range<u64>, group: u64, order: track::Order) -> std::ops::Range<u64> {
	if !run.contains(&group) {
		return run;
	}
	let mut pieces = [run.start..group, group..group + 1, group + 1..run.end]
		.into_iter()
		.filter(|piece| !piece.is_empty());
	let piece = match order {
		track::Order::Ascending => pieces.next(),
		track::Order::Descending => pieces.next_back(),
	};
	piece.expect("the run holds the group")
}

/// A received object's timestamp: `Group ID + Object ID - tie` in the track's `ID_TIMESCALE`
/// (per draft-lcurley-moq-timestamp), else unscaled `Group ID`.
fn object_time(timing: Option<Timescale>, key: u64, object_id: u64, tie: u64) -> Result<crate::Timestamp, Error> {
	match timing {
		Some(timescale) => {
			let dts = key
				.checked_add(object_id)
				.and_then(|sum| sum.checked_sub(tie))
				.ok_or(Error::MalformedTrack)?;
			crate::Timestamp::new(dts, timescale).map_err(|_| Error::Stream(crate::StreamError::NotSupported))
		}
		None => Ok(crate::Timestamp::unscaled(key)),
	}
}

/// A positive terminal Object ID places the track end after this group. If the
/// ordinal is unknown or only GROUP_FIN arrived, frame zero would exclude the group.
fn timed_track_end(group: u64, frame: Option<u64>) -> Result<track::Position, Error> {
	match frame {
		Some(frame) if frame > 0 => Ok(track::Position::new(group, frame)),
		_ => Ok(track::Position::group(
			group.checked_add(1).ok_or(Error::ProtocolViolation)?,
		)),
	}
}

/// Only commit a declared end after the final object and the stream boundary were validated.
fn finish_group(group: crate::recv::Group) -> Result<(), Error> {
	match group.handle().group_fin() {
		Some(end) => group.finish_at(end),
		None => group.finish(),
	}
}

impl GroupIngest {
	/// A timed group starts at its frame 0's time, so the Group ID is where its first
	/// object sits: one this stream carries, by FIRST_OBJECT or at Object ID 0, must sit there.
	fn check_first(&self, group: &crate::recv::Group, id: u64, timestamp: crate::Timestamp) -> Result<(), Error> {
		let first = group.frame_count() == 0 && (self.first_object || id == 0);
		match self.timing.is_some() && first && timestamp.value() != group.start {
			true => Err(Error::Stream(crate::StreamError::TimestampMismatch)),
			false => Ok(()),
		}
	}

	/// Skip the `gap` keys just below the group at `key`, as an object's Prior Group ID Gap
	/// says none of them will ever exist. Best effort: a publisher that sends none leaves
	/// the keys to arrive or be given up. Once per group, since every object naming it must
	/// agree.
	fn skip_prior(&mut self, key: u64, gap: Option<u64>) -> Result<(), Error> {
		let Some(gap) = gap.filter(|gap| *gap > 0) else {
			return Ok(());
		};
		let start = key.checked_sub(gap).ok_or(Error::MalformedTrack)?;
		let Some(track) = self.track.take() else {
			return Ok(());
		};
		// A group that arrived was produced after all: it keeps the group, and the session
		// goes on, as for a lite SUBSCRIBE_SKIP.
		if let Some(cached) = track.skip_received(start..key).iter().next() {
			tracing::warn!(
				track = %track.name(),
				group = key,
				gap,
				cached = cached.start,
				"protocol error: a Prior Group ID Gap covers a group that arrived; keeping the group"
			);
		}
		Ok(())
	}

	fn header(&mut self, group: &group::Producer, info: frame::Info) -> Result<frame::Header, Error> {
		let id = self.prior_object.expect("payload follows object ID");
		// A status object refused for its properties must not have skipped keys already.
		let gap = self.group_gap.take();
		self.skip_prior(group.start, gap)?;
		group.mark_gap(self.prior_object.expect("properties follow Object ID"), self.gap)?;
		let plain = id == group.frame_count() as u64 && self.properties.is_empty();
		let fields = (!plain).then(|| {
			std::sync::Arc::new(crate::model::object::Fields {
				id,
				properties: std::mem::take(&mut self.properties),
			})
		});
		Ok(frame::Header {
			info,
			fields,
			inflated: super::object::inflated(self.inflated, group.compressed())?,
		})
	}

	/// `Ready(Ok(_))` once the stream ends, whether on an object boundary or after an
	/// explicit end-of-group or end-of-track status; a byte past that status is refused as
	/// `MalformedTrack`. The caller finishes or aborts the group; an object cut short
	/// mid-payload was already aborted here with the reason.
	pub(crate) fn poll<R: crate::transport::poll::RecvStream + crate::coding::Pause>(
		&mut self,
		reader: &mut Reader<R, Version>,
		group: &mut crate::recv::Group,
		waiter: &kio::Waiter,
	) -> Poll<Result<Ended, Error>> {
		// An empty object is a few bytes, so a peer keeping them ready must not hold the
		// session's other tasks.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			match &mut self.phase {
				IngestPhase::Delta => {
					ready!(budget.poll_yield(waiter));
					let Some(id_delta) = ready!(reader.poll_varint_maybe(waiter))? else {
						return Poll::Ready(Ok(Ended::Group));
					};
					let id = next_object_id(self.prior_object, id_delta)?;
					let bad_first = match self.timing.is_some() {
						true => self.expected_first.is_some_and(|expected| id < expected),
						false => self.expected_first.is_some_and(|expected| expected != id),
					};
					if self.prior_object.is_none() && bad_first {
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}
					self.prior_object = Some(id);
					self.properties = Default::default();
					self.raw = bytes::Bytes::new();
					self.gap = None;
					self.group_gap = None;
					self.tie = None;
					self.group_fin = false;
					self.inflated = None;
					self.phase = match self.has_extensions {
						true => IngestPhase::ExtSize,
						false => IngestPhase::Size,
					};
				}
				IngestPhase::ExtSize => {
					let ObjectExtensionsLength(size) = ready!(reader.poll_decode(waiter))?;
					self.phase = IngestPhase::ExtBytes { size };
				}
				IngestPhase::ExtBytes { size } => {
					let ext = ready!(reader.poll_read_exact(waiter, *size))?;
					let decoded = super::object::read(&ext, self.version)?;
					self.group_gap = decoded.group_gap;
					self.tie = decoded.tie;
					self.group_fin = decoded.group_fin;
					self.properties = decoded.properties;
					self.raw = ext;
					self.gap = decoded.gap;
					self.inflated = decoded.inflated;
					self.phase = IngestPhase::Size;
				}
				IngestPhase::Size => {
					let size = ready!(reader.poll_varint(waiter))?;
					if size == 0 {
						self.phase = IngestPhase::Status;
						continue;
					}
					if self.group_fin {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					let id = self.prior_object.expect("payload follows object ID");
					if id < self.repeated {
						self.phase = IngestPhase::Skip(SkipPayload::sized(size));
						continue;
					}
					let timestamp = object_time(self.timing, group.start, id, self.tie.unwrap_or(0))?;
					self.check_first(group, id, timestamp)?;
					let header = self.header(group, frame::Info { size, timestamp })?;
					self.phase = IngestPhase::Admit { header };
				}
				IngestPhase::Admit { header } => {
					ready!(reader.poll_admit(waiter, group, header))?;
					let IngestPhase::Admit { header } = std::mem::replace(&mut self.phase, IngestPhase::Delta) else {
						unreachable!()
					};
					// `create_object` is the allocation chokepoint: it rejects an oversized
					// `size` and allocates up front only within the origin's budget, so no
					// pre-check is needed.
					let empty = header.info.size == 0;
					let frame = group.create_object(header)?;
					match empty {
						// An empty object has no payload to read, only properties to admit.
						true => group.restore(frame.finish()?),
						false => self.phase = IngestPhase::Payload { frame },
					}
				}
				IngestPhase::Status => {
					let status = ready!(reader.poll_varint(waiter))?;
					if status == 0 {
						let id = self.prior_object.expect("status follows object ID");
						let timestamp = object_time(self.timing, group.start, id, self.tie.unwrap_or(0))?;
						if self.group_fin {
							if self.timing.is_none() || self.inflated != group.compressed().then_some(0) {
								return Poll::Ready(Err(Error::MalformedTrack));
							}
							self.skip_prior(group.start, self.group_gap)?;
							group.mark_gap(id, self.gap)?;
							group.handle().set_group_fin(
								timestamp.value(),
								crate::model::object::Fields {
									id,
									properties: std::mem::take(&mut self.properties),
								},
							)?;
							self.phase = IngestPhase::Delta;
							continue;
						}
						if id < self.repeated {
							self.phase = IngestPhase::Delta;
							continue;
						}
						self.check_first(group, id, timestamp)?;
						let header = self.header(group, frame::Info { size: 0, timestamp })?;
						self.phase = IngestPhase::Admit { header };
						continue;
					}
					self.properties = super::object::unframed(&self.raw, self.version)?;
					super::object::check_status(&self.properties)?;
					if status == END_OF_GROUP {
						group.mark_gap(self.prior_object.expect("properties follow Object ID"), self.gap)?;
						group.set_end_object(crate::model::object::Fields {
							id: self.prior_object.expect("status follows object ID"),
							properties: std::mem::take(&mut self.properties),
						})?;
						// Allowed even when the header marks the group's end: that bit only
						// lets a FIN imply it, and imquic sends both.
						self.phase = IngestPhase::Finished(Ended::Group);
					} else if status == END_OF_TRACK {
						// Defined on every implemented draft, whether or not the header marks
						// the group's end.
						self.phase = IngestPhase::Finished(Ended::Track {
							object: self.prior_object.expect("status follows object ID"),
							properties: !self.properties.is_empty(),
						});
					} else {
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}
				}
				IngestPhase::Skip(skip) => {
					ready!(skip.poll(waiter, reader))?;
					self.phase = IngestPhase::Delta;
				}
				IngestPhase::Payload { frame } => {
					let failed = ready!(reader.poll_read_frame(waiter, frame)).err();

					let IngestPhase::Payload { frame } = std::mem::replace(&mut self.phase, IngestPhase::Delta) else {
						unreachable!()
					};
					match failed {
						None => group.restore(frame.finish()?),
						Some(err) => {
							// Fail the group with the reason, not the Drop fallback's
							// generic `Dropped`; the peer's reset unless the transport
							// evicted the stream here.
							match reader.evicted() {
								true => frame.evict(),
								false => frame.abort_received(err.clone()),
							}
							return Poll::Ready(Err(err));
						}
					}
				}
				IngestPhase::Finished(ended) => {
					// An object past the group's final one makes the track malformed.
					if ready!(reader.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					let ended = std::mem::replace(ended, Ended::Group);
					return Poll::Ready(Ok(ended));
				}
			}
		}
	}
}

#[cfg(test)]
mod tests;

/// What an update to an Established subscription changes.
struct Update {
	/// The aggregate group span.
	filter: Option<Filter>,
	/// History newly covered by a draft-22 widening.
	fill: Option<ietf::Fill>,
	/// The aggregate subscriber priority, in the model's higher-first terms.
	priority: Option<i8>,
	/// NEW_GROUP_REQUEST.
	new_group: Option<u64>,
	/// The renewed session credential.
	token: Option<RequestToken>,
}

/// A subscription's single wire span: its start and exclusive end group, each open when `None`.
type WireBounds = (Option<u64>, Option<u64>);

/// The single wire span covering `subscription`'s ranges: mixed starts and ranges without one
/// from group zero. A live join started at the group it `joined`: one that holds every start
/// keeps the live join, so a reader adding a range the join already delivers widens nothing. So
/// does a start at that group, as a from-oldest start on a join that began at group 0.
fn wire_bounds(subscription: &track::Subscription, joined: Option<u64>) -> WireBounds {
	let end = subscription.end();
	if let Some(start) = wire_start(subscription) {
		return match joined == Some(start) {
			true => (None, end),
			false => (Some(start), end),
		};
	}
	let first = (subscription.times())
		.filter(|(range, _)| !range.is_empty())
		.filter_map(|(_, time)| time)
		.min();
	let covered = joined.is_some_and(|joined| first.is_none_or(|first| first >= joined));
	let start = match covered {
		true => None,
		false => first.map(|_| 0),
	};
	(start, end)
}

/// The start group a SUBSCRIBE asks from before it knows the live edge, `None` for a live join.
/// A range from the oldest group is history, so it asks from group zero and the publisher
/// delivers the backlog it holds: a wire without ranges can't name the oldest any other way.
fn wire_start(subscription: &track::Subscription) -> Option<u64> {
	// Only a time start can be empty, so every Oldest range delivers something.
	let oldest = (subscription.ranges.iter()).any(|range| range.start == track::Start::Oldest);
	match oldest {
		true => Some(0),
		false => subscription.start(),
	}
}

/// What a SUBSCRIBE asks for: the range it delivers, and the backfill covering a head that
/// range excludes.
#[derive(Debug, Default, PartialEq, Eq)]
struct Join {
	/// The Location Filter, bounding what the subscription itself delivers.
	filter: Filter,

	/// The FILL_PARAMETERS backfill, delivered on its own fetch stream.
	fill: Option<ietf::Fill>,

	/// A draft-18 joining FETCH, sent as its own request after SUBSCRIBE.
	fetch: bool,
}

/// What a moq-lite subscription's group range asks for on the wire.
///
/// moq-lite joins a track at the *start* of the current group, which is a decodable point.
/// Draft-22 spells that as the draft's own current-group join (section 3.5): a Next
/// Object subscription plus a `StartGroup=1` fill, which is the only form a publisher has
/// to honor. It splits the group across two streams, the fill carrying the head and the
/// subscription the tail, which `claim_fill` stitches back into one group producer.
///
/// Earlier drafts have no fill parameter, so a live join uses Largest Object followed
/// by a joining FETCH relative at offset 0 for that group's head.
///
/// A start of group 0 with no end is a filterless SUBSCRIBE on every draft, which our
/// publishers serve from the start of the latest group, and the copy's fills fetch the
/// groups below it as one range FETCH. Draft 20 has no absolute {0, 0} distinct from no
/// filter, so no draft spells one.
///
/// Any other known start group is absolute on every draft and needs no fill: the
/// subscription's own range covers it, including a first burst that overtook its answer.
fn subscribe_join(start: Option<u64>, end: Option<u64>, version: Version) -> Join {
	if start == Some(0) && end.is_none() {
		return Join {
			filter: Filter::Unfiltered,
			fill: None,
			fetch: false,
		};
	}
	if !Filter::is_draft20(version) && start.is_none() {
		return Join {
			filter: Filter::NextObject,
			fill: None,
			fetch: true,
		};
	}

	match start {
		// The live join: everything after the live edge, plus the current group's head.
		None => Join {
			filter: Filter::NextObject,
			fill: Some(ietf::Fill {
				group_order: None,
				// One group back from the next group is the current one.
				filter: Some(Filter::Relative(1)),
				range_filters: false,
			}),
			fetch: false,
		},
		Some(start) => Join {
			filter: Filter::Absolute {
				start: ietf::Location {
					group: start,
					object: 0,
				},
				end: end.and_then(|end| {
					Some(ietf::EndLocation {
						group: end.checked_sub(1)?,
						object: None,
					})
				}),
			},
			fill: None,
			fetch: false,
		},
	}
}

/// Resolve the first absolute ID or a later ID delta without overflowing. Subgroup relay
/// ingest preserves gaps.
fn next_object_id(prior: Option<u64>, delta: u64) -> Result<u64, Error> {
	match prior {
		None => Ok(delta),
		Some(prior) => prior
			.checked_add(delta)
			.and_then(|id| id.checked_add(1))
			.ok_or(Error::Session(SessionError::ProtocolViolation)),
	}
}

#[cfg(test)]
mod object_id_tests;

#[cfg(test)]
mod filter_tests;

/// Draft-22's current-group join, where one group arrives on two streams: the fill fetch
/// stream carries the head and the subscription's own subgroup stream the tail.
#[cfg(test)]
mod stitch_tests;

/// A scripted peer answering SUBSCRIBE then FETCH, so the join is spelled on the wire.
#[cfg(test)]
mod joining_fetch_tests;

/// NEW_GROUP_REQUEST on the upstream subscription, with the original publisher's end of
/// the session played by hand and downstream subscribers joining the relay's copy.
#[cfg(test)]
mod new_group_tests;

/// Track Properties on SUBSCRIBE_OK, with the original publisher's end of the session played
/// by hand.
#[cfg(test)]
mod track_property_tests;

#[cfg(test)]
mod full_track_name_tests;

#[cfg(test)]
mod compression_negotiation_tests;
