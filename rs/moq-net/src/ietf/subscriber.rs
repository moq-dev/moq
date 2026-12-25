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
	Message, Version, cluster, error, error::request, group::ObjectExtensionsLength, namespace, object, peer, priority,
	request_stream, request_update, token, token::RequestToken,
};
#[cfg(test)]
use object::{END_OF_GROUP, END_OF_TRACK};

mod alias_fetch;
pub(super) use alias_fetch::*;
mod announce;
pub(super) use announce::*;
mod plan;
pub(super) use plan::*;
mod ingest;
use crate::tail::{Reading, Settle, Tail};
use crate::util::Later;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use ingest::GroupIngest;
pub(super) use ingest::*;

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
