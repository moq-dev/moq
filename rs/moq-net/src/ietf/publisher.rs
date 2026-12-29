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
	coding::{CancelUnacked, Closing, Reader, Stream, StreamCodes as _, Writer},
	ietf::{self, Control, EndLocation, FetchHeader, FetchType, Filter, Location, RequestId},
	priority::{Priority, PriorityHandle, PriorityQueue},
	track::{Order, Subscription},
};

use super::{
	Message, Version, cluster, error, error::request, namespace, object, peer, priority, request_stream, subscriber,
	token,
};

mod fetch;
use fetch::*;
mod subscribe;
use subscribe::*;
mod respond;
use respond::*;
mod advertise;
use advertise::*;
mod payload;
use payload::*;

pub(in crate::ietf) use advertise::PublishNamespaces;
pub(in crate::ietf) use subscribe::{Publisher, PublisherConfig};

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

/// Ready once the newest group holds an object, unless the upstream never said it has one.
///
/// A moq-lite upstream reports a group's frames before they reach this copy, whose stream may
/// have opened the group already. A snapshot between the two would call the track empty, or
/// name an older group's object, though the first object is on its way. The group ending or a
/// newer one starting settles it too.
///
/// Only for a join at the live edge: SUBSCRIBE_OK names the edge once, and a relay told of no
/// Largest Object takes the track as empty and never asks for its history.
fn poll_first_object(track: &track::Consumer, waiter: &kio::Waiter) -> Poll<()> {
	let Some(reported) = track.reported_frame() else {
		return Poll::Ready(());
	};
	let Some(group) =
		(track.peek_latest()).filter(|group| group.start == reported.group && group_last_id(group).is_none())
	else {
		return Poll::Ready(());
	};
	if group.poll_closed(waiter).is_ready() {
		return Poll::Ready(());
	}
	track.poll_past(Some(track::Position::group(reported.group)), waiter)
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
mod range_fetch_tests;

#[cfg(test)]
mod fill_range_tests;

#[cfg(test)]
mod compression_tests;
