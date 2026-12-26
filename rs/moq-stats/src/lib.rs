#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

//! Publish and consume MoQ traffic stats.
//!
//! `moq-net` collects session and request traffic counters in a
//! [`stats::Registry`](moq_net::stats::Registry); this crate turns that
//! registry into MoQ broadcasts and back:
//!
//! - [`Producer`] drains a registry on an interval and publishes the counters
//!   as JSON tracks on an origin.
//! - [`Consumer`] subscribes to one published stats broadcast and yields typed
//!   frames, for aggregators, dashboards, and billing meters.
//! - [`aggregate::Consumer`] folds every node's broadcast into one merged
//!   view, so a downstream sees a project's total live traffic as if it came
//!   from a single node.
//!
//! # Wire format
//!
//! A [`Producer`] publishes one broadcast per node at `<prefix>/node/<node>`
//! (default prefix `.stats`); parse announce paths back with
//! [`parse_node_path`]. Each announcement carries a fresh [`Identity`](moq_net::Identity) on its
//! route, so a restarted node is a new broadcast at the same path; a reader
//! tells them apart by the announced route's identity. The broadcast carries a
//! `totals.json` track of each [`Tier`](moq_net::stats::Tier)'s [`Totals`] for the identity, and a
//! reader may request any stats label's `<label>/presence.json` track and any
//! broadcast prefix's `<path>/prefix.json` track of [`Prefix`] counters. Each
//! is a compressed [`moq_json::snapshot`] track; compute names with
//! [`TOTALS_TRACK`], [`presence_track`], and [`prefix_track`].
//! On the node broadcast, [`outcomes_track`] carries one [`Outcome`] per frame,
//! using [`moq_json::stream`] records in a separate group per nonempty interval.
//! Every track is keyed by wall-clock milliseconds since the MoQ epoch: a group starts at
//! the time of the publish that opened it, so a presence or prefix track held again keeps its
//! name and opens past every group an earlier hold wrote. A hold drops the keys below its first
//! group as not found rather than skipping them, since a relay may still serve an earlier hold's
//! groups there.
//!
//! Each bucket of leading broadcast-path segments is a compressed
//! `<bucket>/bucket.<epoch>.json` track of [`BucketFrame`]s, one per counter run, carrying the bucket's per-path
//! [`Traffic`] and per-label [`Presence`], listed through the broadcast's
//! track listing while the bucket is live; compute and parse names with
//! [`bucket_track`] and [`parse_bucket_track`]. With
//! [`produce::Config::roots`], each root a session is scoped to also gets its own
//! view at [`root_prefix`]`/node/<node>`, whose tracks exist only while read. The full contract (paths,
//! tracks, and counter semantics) is at
//! <https://doc.moq.dev/concept/stats>.
//!
//! The `poll_*` methods are always available. Enable the `async` feature for their generated
//! async wrappers (the readers' `next`) and [`Publisher`]'s `run`; it is off by default.

pub mod aggregate;
pub mod consume;
pub mod produce;

mod epoch;

pub use consume::Consumer;
pub use moq_net::stats::{Histogram, Outcome};

/// Live session outcomes for one label on the node broadcast.
pub fn outcomes_track(label: impl Into<Path>) -> String {
	keyed_track(&label.into(), OUTCOMES)
}
pub use epoch::{Epoch, InvalidEpoch};
pub use produce::{Producer, Publisher};

use std::collections::BTreeMap;

use moq_net::Path;
use moq_net::stats::{Presence, Traffic};

/// One frame off the totals track: each tier's [`Totals`], keyed by tier label
/// (`""` for the default tier).
pub type TotalsFrame = BTreeMap<String, Totals>;

/// One frame off a presence track: one stats label's sessions, keyed by tier label
/// (`""` for the default tier).
pub type PresenceFrame = BTreeMap<String, Presence>;

/// One frame off a prefix track: one broadcast prefix's [`Prefix`] counters,
/// keyed by tier label (`""` for the default tier).
pub type PrefixFrame = BTreeMap<String, Prefix>;

/// One tier's cumulative counters for a whole bucket: everything its entries
/// sent, received, and connected since the bucket's epoch began, including
/// entries that have since ended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Totals {
	/// Egress: what this node sent.
	pub publisher: Traffic,
	/// Ingress: what this node received.
	pub subscriber: Traffic,
	/// Sessions connected under the bucket's stats labels.
	pub sessions: Presence,
}

impl Totals {
	/// Fold another readout into this one, counter by counter.
	pub fn add(&mut self, other: Totals) {
		self.publisher.add(other.publisher);
		self.subscriber.add(other.subscriber);
		self.sessions.add(other.sessions);
	}
}

/// Egress and ingress traffic for one part of a prefix.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Usage {
	/// Egress: what this node sent.
	pub publisher: Traffic,
	/// Ingress: what this node received.
	pub subscriber: Traffic,
	/// When each side began holding the path announced, on a bucket's path while
	/// it does. Absent from a rollup, and from a relay that predates the field.
	#[serde(skip_serializing_if = "Announced::is_empty")]
	pub announced: Announced,
}

impl Usage {
	/// Sum the counters, keeping the earliest start each side holds.
	pub(crate) fn add(&mut self, other: Usage) {
		self.publisher.add(other.publisher);
		self.subscriber.add(other.subscriber);
		self.announced.add(other.announced);
	}
}

/// When each side of a path began holding it announced, in Unix milliseconds: the
/// moment its held announcements last rose from none, so a broadcast announced
/// again after a gap starts over while overlapping announcements keep one start.
/// A side that holds none is absent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Announced {
	/// Egress: since when this node has announced the path to a peer.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub publisher: Option<u64>,
	/// Ingress: since when a peer has announced the path to this node.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub subscriber: Option<u64>,
}

impl Announced {
	/// Whether neither side holds the path announced.
	pub fn is_empty(&self) -> bool {
		self.publisher.is_none() && self.subscriber.is_none()
	}

	/// Keep the earliest start each side holds.
	pub(crate) fn add(&mut self, other: Announced) {
		let earliest = |a: Option<u64>, b: Option<u64>| a.into_iter().chain(b).min();
		self.publisher = earliest(self.publisher, other.publisher);
		self.subscriber = earliest(self.subscriber, other.subscriber);
	}
}

/// One tier's counters on a prefix track: the rollup of every broadcast path
/// at or under the prefix, the paths at exactly the prefix, and the rollup of
/// each direct child. The rollup sits at the top level, so a [`Totals`] reader
/// parses it unchanged.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Prefix {
	/// Egress under the prefix.
	pub publisher: Traffic,
	/// Ingress under the prefix.
	pub subscriber: Traffic,
	/// The broadcast at exactly the prefix, apart from any nested under it.
	#[serde(rename = "self")]
	pub own: Usage,
	/// Each direct child's rollup, keyed by its next path segment.
	pub children: BTreeMap<String, Usage>,
}

/// One frame off a bucket track: its counter epoch and counters.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct BucketFrame {
	/// Minted each time the bucket's track is created, as the text of a UUIDv7. Every
	/// counter in a frame with a new epoch starts from zero, so a reader keeps each
	/// epoch's counters apart rather than diffing across them.
	pub epoch: Epoch,
	/// Each tier's [`Bucket`] counters, keyed by tier label (`""` for the default
	/// tier).
	#[serde(default)]
	pub tiers: BTreeMap<String, Bucket>,
}

/// One tier's counters on a bucket track: the bucket's totals for the track's
/// epoch, then its live per-path traffic and per-label sessions. The totals sit
/// at the top level, so a [`Totals`] reader parses them unchanged.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Bucket {
	/// Egress: everything the bucket's paths sent this epoch.
	pub publisher: Traffic,
	/// Ingress: everything the bucket's paths received this epoch.
	pub subscriber: Traffic,
	/// Sessions connected under the bucket's stats labels this epoch.
	pub sessions: Presence,
	/// Each live broadcast path's [`Usage`], from its first moved counter until
	/// the relay drops its counters, counting on when the path returns by the next
	/// frame and from zero after a frame without it. A side that never moved is
	/// left off the wire and reads as zero.
	pub paths: BTreeMap<String, Usage>,
	/// Each live stats label's [`Presence`], while a session or request holds
	/// it and on the drain its last one ends.
	pub labels: BTreeMap<String, Presence>,
}

/// The totals track name.
pub const TOTALS_TRACK: &str = "totals.json";

/// The last segment of an outcome track's name.
const OUTCOMES: &str = "outcomes.json";

/// The last segment of a presence track's name.
const PRESENCE: &str = "presence.json";

/// The last segment of a prefix track's name.
const PREFIX: &str = "prefix.json";

/// The last segment of a bucket track's name is `bucket.<epoch>.json`.
const BUCKET_PREFIX: &str = "bucket.";
const BUCKET_SUFFIX: &str = ".json";

/// The presence track name for a stats label: `<label>/presence.json`, or
/// `presence.json` for the empty label. Served only while requested, and keyed by
/// wall-clock milliseconds: a hold opens its first group at the current time, past every
/// group an earlier hold of the name wrote, and drops the keys below it as not found.
pub fn presence_track(label: impl Into<Path>) -> String {
	keyed_track(&label.into(), PRESENCE)
}

/// The prefix track name for a broadcast prefix: `<path>/prefix.json`, or
/// `prefix.json` for the empty prefix. Served only while requested, and keyed by
/// wall-clock milliseconds like [`presence_track`].
pub fn prefix_track(path: impl Into<Path>) -> String {
	keyed_track(&path.into(), PREFIX)
}

/// The track name for one counter run of a bucket: `<bucket>/bucket.<epoch>.json`,
/// or `bucket.<epoch>.json` for the empty bucket.
///
/// Each run has its own name and counts from zero, so no name is ever reused for other
/// counters. On the node's broadcast its first MoQ group is where they start; a root's view
/// counts from the start but writes a group only while someone reads it, so its first group
/// can carry earlier counts. A reader finds the current run through the broadcast's track
/// listing.
pub fn bucket_track(bucket: impl Into<Path>, epoch: &Epoch) -> String {
	keyed_track(&bucket.into(), &format!("{BUCKET_PREFIX}{epoch}{BUCKET_SUFFIX}"))
}

/// The bucket and counter run a bucket track name carries; `None` for any other
/// name. The inverse of [`bucket_track`], for reading a stats broadcast's track
/// listing.
pub fn parse_bucket_track(name: &str) -> Option<(Path, Epoch)> {
	let (key, kind) = match name.rsplit_once('/') {
		Some((key, kind)) if !key.is_empty() => (key, kind),
		Some(_) => return None,
		None => ("", name),
	};
	let epoch = kind.strip_prefix(BUCKET_PREFIX)?.strip_suffix(BUCKET_SUFFIX)?;
	Some((Path::new(key).ok()?, epoch.parse().ok()?))
}

/// The name of `bucket`'s run that `broadcast` lists now.
///
/// Fails with the listing's own error, with [`NotFound`](moq_net::StreamError::NotFound) once the
/// listing synced without the bucket, or with [`Unroutable`](moq_net::StreamError::Unroutable) when
/// the broadcast ended before it synced.
#[cfg(test)]
pub(crate) async fn listed_bucket_track(
	broadcast: &moq_net::broadcast::Consumer,
	bucket: &Path,
) -> std::result::Result<String, moq_net::Error> {
	use moq_net::broadcast::{Kind, Listed, TracksEvent};
	let mut listed = None;
	let mut tracks = broadcast.tracks()?;
	while let Some(event) = tracks.next().await? {
		match event {
			TracksEvent::Added {
				name,
				info: Listed::Track(_),
				..
			} if parse_bucket_track(&name).is_some_and(|(b, _)| b == *bucket) => {
				listed = Some(name.to_string());
			}
			TracksEvent::Removed {
				kind: Kind::Track,
				name,
				..
			}
			| TracksEvent::Finished {
				kind: Kind::Track,
				name,
				..
			} if listed.as_deref() == Some(&*name) => {
				listed = None;
			}
			TracksEvent::Synced => return listed.ok_or(moq_net::Error::Stream(moq_net::StreamError::NotFound)),
			_ => {}
		}
	}
	// The broadcast ended before the listing synced, so only another route can say.
	Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))
}

/// `<key>/<kind>`, or `<kind>` for the empty key.
fn keyed_track(key: &Path, kind: &str) -> String {
	match key.is_empty() {
		true => kind.to_string(),
		false => format!("{}/{kind}", key.as_str()),
	}
}

/// The stats label a presence track name requests; `None` for any other name.
/// The inverse of [`presence_track`].
pub(crate) fn parse_presence_track(name: &str) -> Option<Path> {
	parse_keyed_track(name, PRESENCE)
}

/// The broadcast prefix a prefix track name requests; `None` for any other
/// name. The inverse of [`prefix_track`].
pub(crate) fn parse_prefix_track(name: &str) -> Option<Path> {
	parse_keyed_track(name, PREFIX)
}

/// The key a `<key>/<kind>` name requests: the last segment picks the kind and
/// everything before it is the key, so names stay injective across kinds.
fn parse_keyed_track(name: &str, kind: &str) -> Option<Path> {
	let key = match name.strip_suffix(kind)? {
		"" => "",
		rest => rest.strip_suffix('/').filter(|key| !key.is_empty())?,
	};
	// Only a valid key round-trips, so each key has exactly one name.
	Path::new(key).ok()
}

/// The prefix a root's own stats publish under: `<prefix>/root/<root>`, with `root`
/// escaped into one segment so no two roots share a prefix.
///
/// A [`Producer`] with [`produce::Config::roots`] publishes each root's view at
/// `<this>/node/<node>`, and a relay mounts this prefix at `<root>/<prefix>`, so a
/// session scoped to the root reads its stats at `<prefix>/node/<node>` like the
/// top-level ones. Fails if the result is not a valid path, such as a root too
/// long to nest.
pub fn root_prefix(prefix: &Path, root: &Path) -> std::result::Result<Path, moq_net::path::Error> {
	let segment = Path::new(&moq_net::path::escape(root.as_str()))?;
	prefix.join(&Path::from_static(ROOT))?.join(&segment)
}

/// The category segment root views publish under, beside `node`.
const ROOT: &str = "root";

/// The node a stats broadcast path names: `<prefix>/node/<node>` yields
/// `<node>`, and `<prefix>/node` the empty node.
///
/// Returns `None` when the path is not under `prefix` or has no `node`
/// category segment right after it, which also filters out sibling categories
/// another producer may publish under the same prefix.
pub fn parse_node_path(prefix: impl Into<Path>, path: impl Into<Path>) -> Option<Path> {
	let prefix: Path = prefix.into();
	let path: Path = path.into();
	let rest = if prefix.is_empty() {
		path.as_str()
	} else {
		path.as_str().strip_prefix(prefix.as_str())?.strip_prefix('/')?
	};
	let node = match rest.strip_prefix("node")? {
		"" => "",
		node => node.strip_prefix('/')?,
	};
	Path::new(node).ok()
}

/// Errors produced while publishing or consuming stats.
#[derive(thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum Error {
	/// An error from the underlying track or broadcast.
	#[error(transparent)]
	Net(#[from] moq_net::Error),

	/// An error decoding or encoding a stats frame.
	#[error(transparent)]
	Json(#[from] moq_json::Error),

	/// A [`Producer`] was configured with a publish interval under a millisecond.
	#[error("publish interval must be at least 1 ms")]
	ShortInterval,

	/// A [`Producer`]'s prefix is empty, which would leave every path unmetered.
	#[error("stats prefix must not be empty")]
	EmptyPrefix,

	/// A [`Producer`]'s prefix is not a valid broadcast path, such as one too long.
	#[error("invalid stats prefix: {0}")]
	InvalidPrefix(moq_net::path::Error),

	/// An [`aggregate::Consumer`] was configured with a zero grace.
	#[error("aggregate grace must be non-zero")]
	ZeroGrace,
}

/// A [`Result`](std::result::Result) using this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn outcome_records_round_trip() {
		let values: Vec<serde_json::Value> = serde_json::from_str(include_str!("../outcomes.json")).unwrap();
		for value in values {
			let event: Outcome = serde_json::from_value(value.clone()).unwrap();
			assert_eq!(serde_json::to_value(event).unwrap(), value);
		}
	}

	#[test]
	fn bucket_epoch_wire_values() {
		// Readers keep the text opaque, including values that are not UUIDs.
		for text in ["0192f4e6-7b8a-7c3d-9e1f-2a3b4c5d6e7f", "legacy", "~minted", "é.\0"] {
			let json = serde_json::json!({ "epoch": text, "tiers": {} });
			let frame: BucketFrame = serde_json::from_value(json.clone()).unwrap();
			assert_eq!(frame.epoch.as_str(), text);
			assert_eq!(serde_json::to_value(frame).unwrap(), json);
			assert_eq!(Epoch::try_from(text.to_string()).unwrap(), text.parse().unwrap());
		}

		for epoch in [
			serde_json::json!(""),
			// An epoch names a track segment, so it holds no `/`.
			serde_json::json!("a/b"),
			serde_json::json!(null),
			serde_json::json!(1),
			serde_json::json!([]),
			serde_json::json!({}),
		] {
			assert!(serde_json::from_value::<BucketFrame>(serde_json::json!({ "epoch": epoch })).is_err());
		}
		assert!(serde_json::from_value::<BucketFrame>(serde_json::json!({})).is_err());
		assert!("".parse::<Epoch>().is_err());
		assert!(Epoch::try_from(String::new()).is_err());
	}

	#[test]
	fn parse_node_path_variants() {
		let parse =
			|path: &str| parse_node_path(moq_net::Path::from_static(".stats"), moq_net::Path::new(path).unwrap());

		assert_eq!(parse(".stats/node/sjc"), Some(Path::from_static("sjc")));
		assert_eq!(
			parse(".stats/node/sjc/1"),
			Some(Path::from_static("sjc/1")),
			"multi-segment node"
		);
		assert_eq!(parse(".stats/node"), Some(Path::empty()), "nodeless path");

		// Not ours: wrong prefix, a sibling category, or anything between.
		assert_eq!(parse("other/node/sjc"), None);
		assert_eq!(parse(".stats/cluster/sjc"), None, "sibling category filtered");
		assert_eq!(parse(".stats/nodes/sjc"), None, "a longer segment is not `node`");
		assert_eq!(parse(".stats/acme/node/sjc"), None, "a segment before `node`");
	}

	#[test]
	fn track_names() {
		assert_eq!(TOTALS_TRACK, "totals.json");
		assert_eq!(
			presence_track(moq_net::Path::from_static("acme/live")),
			"acme/live/presence.json"
		);
		assert_eq!(presence_track(moq_net::Path::from_static("")), "presence.json");
		assert_eq!(
			prefix_track(moq_net::Path::from_static("acme/live")),
			"acme/live/prefix.json"
		);
		assert_eq!(prefix_track(moq_net::Path::from_static("")), "prefix.json");
	}

	#[test]
	fn presence_track_names_round_trip() {
		for label in ["", "acme", "acme/live", "a.json", "x/presence.json", "publisher", "z"] {
			let name = presence_track(moq_net::Path::new(label).unwrap());
			assert_eq!(
				parse_presence_track(&name),
				Some(Path::try_from(label).unwrap()),
				"{name}"
			);
		}

		// Names no label produces, including ones with an empty segment, which would give
		// one label two names, and the retired `.z` sibling.
		for name in [
			"publisher.json",
			"acme/publisher.json",
			"sessions.json",
			"acme/sessions.json",
			"totals.json",
			"xpresence.json",
			"/presence.json",
			"acme//presence.json",
			"a//b/presence.json",
			"/a/presence.json",
			"presence.json.z",
		] {
			assert_eq!(parse_presence_track(name), None, "{name}");
		}
	}

	#[test]
	fn prefix_track_names_round_trip() {
		for path in [
			"",
			"acme",
			"acme/live",
			"a.json",
			"x/prefix.json",
			"x/presence.json",
			"publisher",
		] {
			let name = prefix_track(moq_net::Path::new(path).unwrap());
			assert_eq!(parse_prefix_track(&name), Some(Path::try_from(path).unwrap()), "{name}");
			assert_eq!(parse_presence_track(&name), None, "{name} is not a presence track");
		}

		for name in [
			"publisher.json",
			"acme/publisher.json",
			"presence.json",
			"acme/presence.json",
			"totals.json",
			"xprefix.json",
			"/prefix.json",
			"acme//prefix.json",
			"prefix.json.z",
		] {
			assert_eq!(parse_prefix_track(name), None, "{name}");
		}
	}

	#[test]
	fn bucket_track_names_round_trip() {
		for (bucket, epoch) in [
			("", "0192f4e6-7b8a-7c3d-9e1f-2a3b4c5d6e7f"),
			("acme", "legacy"),
			("acme/live", "é.\0"),
		] {
			let epoch: Epoch = epoch.parse().unwrap();
			let name = bucket_track(Path::new(bucket).unwrap(), &epoch);
			assert_eq!(
				parse_bucket_track(&name),
				Some((Path::new(bucket).unwrap(), epoch)),
				"{name}"
			);
		}
		for name in [
			"bucket.json",
			"acme/bucket.json",
			"acme/bucket..json",
			"/bucket.x.json",
			"acme/group.x.json",
			"acme/totals.json",
		] {
			assert_eq!(parse_bucket_track(name), None, "{name}");
		}
	}

	#[test]
	fn prefix_entry_reads_as_totals() {
		let mut prefix = Prefix::default();
		prefix.publisher.bytes = 7;
		prefix.own.publisher.bytes = 3;
		prefix.children.insert("cam".into(), Usage::default());
		let json = serde_json::to_value(&prefix).unwrap();
		assert_eq!(json["self"]["publisher"]["bytes"], 3);
		assert!(json["children"]["cam"]["subscriber"].is_object());
		let totals: Totals = serde_json::from_value(json.clone()).unwrap();
		assert_eq!(totals.publisher.bytes, 7, "a totals reader reads the rollup");
		assert_eq!(serde_json::from_value::<Prefix>(json).unwrap(), prefix);
	}
}
