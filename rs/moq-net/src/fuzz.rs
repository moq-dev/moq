//! Test support, enabled by the `_fuzz` feature: fuzz target bodies for the wire codecs and
//! sessions and their seeds, plus the hooks the benches and `moq-net-tests` reach private
//! state through.
//!
//! Each codec target takes raw fuzzer bytes, drives a decoder, and checks that whatever
//! came out survives a re-encode; the session targets are described in `session`. The bodies live in the crate
//! rather than in the root `fuzz/` package's shims because the `lite` and `ietf` modules are
//! private modules, so an outside harness cannot reach a single decoder. Keeping them
//! here also lets the tests in `src/fuzz/tests.rs` replay them on stable, which is what turns a crash
//! the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

macro_rules! lite_message {
	($kind:expr, $version:expr, $visit:ident) => {
		match $kind {
			0 => $visit!(lite::Setup, "Setup", $version),
			1 => $visit!(lite::SessionInfo, "SessionInfo", $version),
			2 => $visit!(lite::AnnounceInit, "AnnounceInit", $version),
			3 => $visit!(lite::AnnounceRequest, "AnnounceRequest", $version),
			4 => $visit!(lite::AnnounceOk, "AnnounceOk", $version),
			5 => $visit!(lite::AnnounceBroadcast, "AnnounceBroadcast", $version),
			6 => $visit!(lite::Subscribe<'_>, "Subscribe", $version),
			7 => $visit!(lite::SubscribeOk, "SubscribeOk", $version),
			8 => $visit!(lite::SubscribeStart, "SubscribeStart", $version),
			9 => $visit!(lite::SubscribeEnd, "SubscribeEnd", $version),
			10 => $visit!(lite::SubscribeUpdate, "SubscribeUpdate", $version),
			11 => $visit!(lite::SubscribeDrop, "SubscribeDrop", $version),
			12 => $visit!(lite::SubscribeResponse, "SubscribeResponse", $version),
			13 => $visit!(lite::Group, "Group", $version),
			14 => $visit!(lite::Goaway<'_>, "Goaway", $version),
			15 => $visit!(lite::Track<'_>, "Track", $version),
			16 => $visit!(lite::TrackInfo, "TrackInfo", $version),
			17 => $visit!(lite::Probe, "Probe", $version),
			18 => $visit!(datagram),
			19 => $visit!(lite::Parameters, "Parameters", $version),
			20 => $visit!(lite::ietf::TrackProperties, "TrackProperties", $version),
			21 => $visit!(lite::Tracks, "Tracks", $version),
			22 => $visit!(lite::TracksEvent<'_>, "TracksEvent", $version),
			23 => $visit!(lite::Auth, "Auth", $version),
			24 => $visit!(lite::AuthOk, "AuthOk", $version),
			25 => $visit!(lite::AuthError, "AuthError", $version),
			26 => $visit!(lite::AuthReply, "AuthReply", $version),
			27 => $visit!(crate::setup::Client, "ClientSetup", crate::Version::lite($version)),
			28 => $visit!(crate::setup::Server, "ServerSetup", crate::Version::lite($version)),
			29 => $visit!(lite::Datagrams<'_>, "Datagrams", $version),
			30 => $visit!(lite::DatagramsUpdate, "DatagramsUpdate", $version),
			31 => $visit!(lite::DatagramsInfo, "DatagramsInfo", $version),
			32 => $visit!(lite::Fetch<'_>, "Fetch", $version),
			_ => unreachable!("kind is taken modulo LITE_KINDS"),
		}
	};
}

macro_rules! ietf_message {
	($kind:expr, $version:expr, $visit:ident) => {
		match $kind {
			0 => $visit!(ietf::GoAway<'_>, "GoAway", $version),
			1 => $visit!(ietf::Fetch<'_>, "Fetch", $version),
			2 => $visit!(ietf::FetchOk, "FetchOk", $version),
			3 => $visit!(ietf::FetchHeader, "FetchHeader", $version),
			4 => $visit!(ietf::FetchType<'_>, "FetchType", $version),
			5 => $visit!(ietf::PublishNamespace, "PublishNamespace", $version),
			6 => $visit!(ietf::TrackStatus<'_>, "TrackStatus", $version),
			7 => $visit!(ietf::Publish<'_>, "Publish", $version),
			8 => $visit!(ietf::PublishOk, "PublishOk", $version),
			9 => $visit!(ietf::PublishDone<'_>, "PublishDone", $version),
			10 => $visit!(ietf::PublishSkipped<'_>, "PublishSkipped", $version),
			11 => $visit!(ietf::Subscribe<'_>, "Subscribe", $version),
			12 => $visit!(ietf::SubscribeOk, "SubscribeOk", $version),
			13 => $visit!(ietf::SubscribeUpdate, "SubscribeUpdate", $version),
			14 => $visit!(ietf::SubscribeNamespace, "SubscribeNamespace", $version),
			15 => $visit!(ietf::Namespace, "Namespace", $version),
			16 => $visit!(ietf::NamespaceDone, "NamespaceDone", $version),
			17 => $visit!(ietf::RequestOk, "RequestOk", $version),
			18 => $visit!(ietf::RequestError<'_>, "RequestError", $version),
			19 => $visit!(ietf::GroupHeader, "GroupHeader", $version),
			20 => $visit!(ietf::Parameters, "Parameters", $version),
			21 => $visit!(ietf::Location, "Location", $version),
			22 => $visit!(ietf::FetchObject, "FetchObject", $version),
			23 => $visit!(ietf::PublishNamespaceUpdate, "PublishNamespaceUpdate", $version),
			24 => $visit!(ietf::ObjectDatagram, "ObjectDatagram", $version),
			25 => $visit!(ietf::SubscribeTracks, "SubscribeTracks", $version),
			IETF_SETUP_KIND => $visit!(setup),
			_ => unreachable!("kind is taken modulo IETF_KINDS"),
		}
	};
}

mod corpus;
pub use corpus::record;
mod ingest;
mod mesh;
mod request;
mod session;

pub use ingest::ingest;
pub use mesh::{RouteMesh, RouteShape, RouteTally};
pub use request::request;
pub use session::{session_ietf, session_lite, session_lite_advancing, session_then_idle};

/// A session combining many tokens' grants, for the claims bench.
#[cfg(feature = "_fuzz")]
pub use crate::auth::TokenBench;
/// Lite-07 claims, request edits, and grant changes for the claims bench.
#[cfg(feature = "_fuzz")]
pub use crate::lite::{ClaimBench, ClaimShape, GrantBench, RequestBench};
/// Lite-07 publisher run loops for the publisher bench.
pub use crate::lite::{CoverageBench, UpdateBench};
#[cfg(feature = "_fuzz")]
pub use crate::model::{HeadSwitch, SkipSwitch};

use bytes::Bytes;

use crate::{
	Hops, Path, broadcast, cache, coding,
	coding::{Decode, Decoder, Encode, Encoder, Form, varint},
	frame, group, ietf, lite,
	model::track::MissRuns,
	path::Relative,
	track,
};

/// One fuzz target body: it returns whether the input decoded, which is what
/// [`seeds`] is checked against.
pub type Target = fn(&[u8]) -> bool;

/// A track holding a fragmented drop set, read by wire cursors, for the drop-set bench.
pub struct DropSet {
	_broadcast: broadcast::Producer,
	track: track::Producer,
	readers: Vec<track::Subscriber>,
	shape: (usize, u64, u64, u64),
	/// Runs added since the track was built, and since the readers subscribed.
	added: u64,
	fresh: u64,
	next: u64,
	waiter: kio::Waiter,
}

impl DropSet {
	/// `runs` disjoint dropped runs of `span` keys each, read by `readers` wire cursors
	/// whose ranges hold the newest `reported` of them, each already reported.
	pub fn new(readers: usize, runs: u64, reported: u64, span: u64) -> Self {
		let broadcast = broadcast::Producer::new(broadcast::Info::default());
		let track = broadcast.create_track("drops", track::Info::default()).unwrap();
		// One run short: subscribing adds it.
		let built = runs.saturating_sub(1);
		for run in 0..built {
			track.drop_groups(run * (span + 1)..run * (span + 1) + span);
		}
		let mut set = Self {
			_broadcast: broadcast,
			track,
			readers: Vec::new(),
			shape: (readers, runs, reported, span),
			added: 0,
			fresh: 0,
			next: built * (span + 1),
			waiter: kio::Waiter::noop(),
		};
		set.subscribe();
		set.added = 0;
		set
	}

	/// Replace every reader with one holding the newest `reported` runs, each reported.
	///
	/// The newest run is dropped after they subscribe, so the first drop a caller times
	/// does not carry the one-off cost of a fresh track or cursor.
	fn subscribe(&mut self) {
		let (readers, _, reported, span) = self.shape;
		self.readers.clear();
		let from = self.next.saturating_sub(reported.saturating_sub(1) * (span + 1));
		for _ in 0..readers {
			let mut reader = self.track.subscribe(None).with_range(from..);
			while reader.poll_drop(&self.waiter).is_ready() {}
			self.readers.push(reader);
		}
		self.drop_one();
		self.fresh = 0;
	}

	/// Restore the counts `new` was given before either grows by more than a sixteenth:
	/// rebuild the track once its runs have, otherwise resubscribe once the readers' have.
	pub fn hold(&mut self) {
		let (readers, runs, reported, span) = self.shape;
		if self.added >= (runs / 16).max(1) {
			*self = Self::new(readers, runs, reported, span);
		} else if self.fresh >= (reported / 16).max(1) {
			self.subscribe();
		}
	}

	/// Drop one more run above the rest, and have every reader report it.
	pub fn drop_one(&mut self) {
		let span = self.shape.3;
		let start = self.next;
		self.next += span + 1;
		self.track.drop_groups(start..start + span);
		for reader in &mut self.readers {
			assert!(reader.poll_drop(&self.waiter).is_ready(), "the new run is owed");
			assert!(reader.poll_drop(&self.waiter).is_pending(), "nothing else is");
		}
		self.added += 1;
		self.fresh += 1;
	}
}

/// Build a cached group with optional private object fields for model benchmarks.
pub fn object_group(frames: usize, properties: bool) -> (broadcast::Producer, track::Producer, group::Finished) {
	let broadcast = broadcast::Producer::new(broadcast::Info::default());
	// Object properties come from a moq-transport publisher, whose draft serialized them.
	let info = track::Info {
		properties: properties.then(|| {
			std::sync::Arc::new(crate::model::object::TrackProperties {
				version: ietf::Version::Draft22,
				values: Vec::new(),
			})
		}),
		..Default::default()
	};
	let track = broadcast.received_track("objects", info).unwrap();
	let mut group = track.append_next().unwrap();
	let payload = Bytes::from_static(&[0; 64]);
	for id in 0..frames {
		let fields = properties.then(|| {
			std::sync::Arc::new(crate::model::object::Fields {
				id: id as u64,
				properties: crate::model::object::Properties {
					block: crate::ietf::object::block(
						&[crate::model::object::Property {
							id: 0x80,
							value: crate::model::object::Value::Int(96_000),
						}],
						ietf::Version::Draft22,
					)
					.unwrap(),
				},
			})
		});
		let header = frame::Header {
			info: frame::Info {
				size: payload.len() as u64,
				timestamp: crate::Timestamp::unscaled(group.start),
			},
			fields,
			inflated: None,
		};
		let mut frame = group.create_object(header).unwrap();
		frame.write(payload.clone()).unwrap();
		group = frame.finish().unwrap();
	}
	(broadcast, track, group.finish().unwrap())
}

/// The moq-timestamp Object ID of a timed group's last frame, which a moq-transport join
/// reports as its Largest Object.
pub fn last_timed_id(group: &group::Consumer) -> Option<u64> {
	group.last_object_edge().map(|object| object.id)
}

/// A private frame batch for the model's batch read and write benchmarks.
#[derive(Default)]
pub struct FrameBatch<const N: usize>(frame::Buffer<N>);

impl<const N: usize> FrameBatch<N> {
	/// An empty batch for the private frame benchmark.
	pub fn new() -> Self {
		Self(frame::Buffer::new())
	}
	/// Queue a whole frame for the batch write benchmark.
	pub fn push(&mut self, frame: frame::Frame) -> Result<(), frame::Frame> {
		self.0.push(frame)
	}
	/// Write the queued frames through the private batch writer.
	pub fn write(&mut self, group: &mut group::Producer) -> crate::Result<()> {
		group.write_frames(&mut self.0)
	}
	/// Read through the private whole-frame batch reader.
	pub async fn read(&mut self, group: &mut group::Consumer) -> crate::Result<&mut [frame::Frame]> {
		group.read_frames(&mut self.0).await
	}
}

/// The relay's private object batch, including metadata, for delivery benchmarks.
#[derive(Default)]
pub struct ObjectBatch<const N: usize>(arrayvec::ArrayVec<frame::Object, N>);

impl<const N: usize> ObjectBatch<N> {
	/// An empty relay object batch.
	pub fn new() -> Self {
		Self(arrayvec::ArrayVec::new())
	}
	/// Fill the batch exactly as relay egress does, preserving all object fields.
	pub fn poll_read(
		&mut self,
		waiter: &kio::Waiter,
		group: &mut group::Consumer,
	) -> std::task::Poll<crate::Result<usize>> {
		group.poll_read_objects(waiter, &mut self.0)
	}
	/// Visit every object without discarding its relay metadata.
	pub fn inspect(&self) {
		for object in &self.0 {
			std::hint::black_box(object);
		}
	}
}

/// Private canonical-owner fixture for size and final-storage cleanup benchmarks.
pub struct CanonicalStorage(crate::model::group::StorageBench);

impl CanonicalStorage {
	/// Heap and bill for an attached, indexed group, excluding sibling vector capacity.
	#[cfg(feature = "_fuzz")]
	pub fn group_heap(live: fn() -> usize) -> (usize, u64) {
		crate::model::group::StorageBench::group_heap(live)
	}

	/// A group of `frames` 64-byte frames, each held by `views` extra owners.
	pub fn new(frames: usize, views: usize) -> Self {
		Self(crate::model::group::StorageBench::new(frames, views))
	}

	/// A group of `frames` 64-byte frames, each streamed in two chunks.
	pub fn chunked(frames: usize) -> Self {
		Self(crate::model::group::StorageBench::chunked(frames))
	}

	/// The group's stored bytes.
	pub fn size(&self) -> u64 {
		self.0.size()
	}
}

/// A session at its live-edge budget whose every write reclaims, for the edges bench.
pub struct LiveEdges(crate::model::track::EdgesBench);

impl LiveEdges {
	/// `quiet` edges holding a `frame`-byte frame nobody read, and one written edge.
	pub fn new(quiet: usize, frame: usize) -> Self {
		Self(crate::model::track::EdgesBench::new(quiet, frame))
	}

	/// Write a `frame`-byte frame to the written edge and read it.
	pub fn write(&mut self) {
		self.0.write()
	}
}

/// A ranked read draining a backlog stale for its live join, for the publisher bench.
pub struct RankedDrain(crate::model::track::RankedBench);

impl RankedDrain {
	/// A backlog of `backlog` groups, all but the newest two stale for the live join.
	pub fn new(backlog: u64) -> Self {
		Self(crate::model::track::RankedBench::new(backlog))
	}

	/// One group ready among `count` ranges at two priorities.
	pub fn ranges(count: u64) -> Self {
		Self(crate::model::track::RankedBench::ranges(count, false))
	}

	/// Only the lower priority has groups, in every gap of the higher priority.
	pub fn gaps(count: u64) -> Self {
		Self(crate::model::track::RankedBench::ranges(count, true))
	}

	/// A descending backlog after adding empty ranges above it.
	pub fn edited(count: u64) -> Self {
		Self(crate::model::track::RankedBench::edited(count))
	}

	/// Hand out every stale group by rank.
	pub fn drain(&mut self) {
		self.0.drain()
	}
}

/// Fetches parked on groups a subscription still feeds, for the track bench.
pub struct MissProbe(crate::model::track::MissBench);

impl MissProbe {
	/// `readers` fetches, each awaiting groups that `runs` skipped keys split apart.
	pub fn skipped(readers: usize, runs: u64) -> Self {
		Self::new(readers, runs, MissRuns::Skipped)
	}

	/// [`Self::skipped`], split by keys the feed dropped for itself alone.
	pub fn dropped(readers: usize, runs: u64) -> Self {
		Self::new(readers, runs, MissRuns::Dropped)
	}

	/// [`Self::skipped`], split by keys the feed's ranges leave out.
	pub fn unfed(readers: usize, runs: u64) -> Self {
		Self::new(readers, runs, MissRuns::Unfed)
	}

	fn new(readers: usize, runs: u64, kind: MissRuns) -> Self {
		Self(crate::model::track::MissBench::new(readers, runs, kind))
	}

	/// Run every reader's miss probe with nothing changed since its last.
	pub fn probe(&mut self) {
		self.0.probe()
	}

	/// Skip one more awaited group, and have every reader's miss probe take it in.
	pub fn skip(&mut self) {
		self.0.skip()
	}

	/// Restore the runs `new` was given once skips grow them by a sixteenth.
	pub fn hold(&mut self) {
		self.0.hold()
	}
}

/// A track whose live join judges a run of empty groups, for the track bench.
pub struct EmptyJoin(crate::model::track::JoinBench);

impl EmptyJoin {
	/// `empty` empty groups beneath a stamped edge whose span outruns the join's budget.
	pub fn new(empty: u64) -> Self {
		Self(crate::model::track::JoinBench::new(empty))
	}

	/// Read from the first empty group, newest first.
	pub fn reader(&self) -> track::Subscriber {
		self.0.reader()
	}

	/// Place a live join at the oldest group, returning where it starts.
	pub fn join(&self) -> u64 {
		self.0.join()
	}
}

/// A front with standbys on, for the standby bench.
pub struct Standbys(crate::model::StandbyBench);

impl Standbys {
	/// `tracks` read tracks, each watching one of `alternates` alternate routes.
	pub fn new(tracks: usize, alternates: usize) -> Self {
		Self(crate::model::StandbyBench::new(tracks, alternates))
	}

	/// A reader arriving on one more track and leaving it.
	pub fn churn(&mut self) {
		self.0.churn()
	}
}

/// A judge's path stacked with other identities, for the rivals bench.
pub struct Rivals(crate::model::RivalBench);

impl Rivals {
	/// The judged identity winning a path with `identities` others announced behind it.
	pub fn new(identities: usize) -> Self {
		Self(crate::model::RivalBench::new(identities))
	}

	/// One more identity announcing at the path and leaving it, the judge looking again after each.
	pub fn churn(&mut self) {
		self.0.churn()
	}

	/// A pass beginning, walking the path's ranking once for its members.
	pub fn pass(&self) -> usize {
		self.0.pass()
	}
}

/// An origin holding a verdict at each of many paths, for the rivals bench.
pub struct Verdicts(crate::model::VerdictBench);

impl Verdicts {
	/// `verdicts` paths, each with a silent identity demoted for a live one.
	pub fn new(verdicts: usize) -> Self {
		Self(crate::model::VerdictBench::new(verdicts))
	}

	/// A route announcing at a path no verdict holds at, and leaving it.
	pub fn churn(&mut self) {
		self.0.churn()
	}
}

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-net/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[
	("lite", lite_wire),
	("announce", announce_stream),
	("ietf", ietf_wire),
	("varint", varint),
	("path", path),
	("ingest", ingest),
	("request", request),
	("session_lite", session_lite),
	("session_ietf", session_ietf),
];

/// The moq-lite versions a target decodes at, selected by the input's first byte.
const LITE_VERSIONS: &[lite::Version] = &[
	lite::Version::Lite01,
	lite::Version::Lite02,
	lite::Version::Lite03,
	lite::Version::Lite04,
	lite::Version::Lite05,
	lite::Version::Lite06,
	lite::Version::Lite07,
];

/// The drafts in the original modulo selector and the moq-lite ingest settings.
const LEGACY_IETF_VERSIONS: &[ietf::Version] =
	&[ietf::Version::Draft18, ietf::Version::Draft20, ietf::Version::Draft22];

const DRAFT23_SELECTOR: u8 = 23;

/// Give draft-23 its own selector so the modulo mapping in stored inputs stays valid.
fn ietf_version(selector: u8) -> ietf::Version {
	match selector {
		DRAFT23_SELECTOR => ietf::Version::Draft23,
		_ => LEGACY_IETF_VERSIONS[selector as usize % LEGACY_IETF_VERSIONS.len()],
	}
}

/// One seed selector and version for each moq-transport draft.
fn ietf_versions() -> impl Iterator<Item = (u8, ietf::Version)> {
	(0..LEGACY_IETF_VERSIONS.len() as u8)
		.chain([DRAFT23_SELECTOR])
		.map(|selector| (selector, ietf_version(selector)))
}

/// How many types [`lite_wire`] dispatches over.
const LITE_KINDS: u8 = 33;

/// How many types [`ietf_wire`] dispatches over.
const IETF_KINDS: u8 = 27;

const IETF_SETUP_KIND: u8 = 26;

/// Decode a `T`, then check that our own encoding of it reads back as itself.
///
/// Returns whether the input decoded.
///
/// An encode failure is a legitimate outcome rather than a finding: a value can decode
/// at a version that cannot express it again (a duration past the varint range, a
/// message a later draft dropped). What is never legitimate is emitting bytes we then
/// refuse, or refuse to consume in full, since the peer's decoder is this same code.
/// The second encoding must also match the first byte for byte.
///
/// `scratch` holds our own encoding while the second decode borrows it, as the first
/// borrows `data`.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn roundtrip<'a, T, V>(data: &'a [u8], scratch: &'a mut Vec<u8>, version: V) -> bool
where
	T: Decode<'a, V> + Encode<V>,
	V: Copy + Into<Form>,
{
	let mut reader = Decoder::new(data, version.into());
	let decoded = match T::decode(&mut reader, version) {
		Ok(decoded) => decoded,
		Err(coding::DecodeError::Short) => {
			assert!(reader.need() > data.len(), "short read inside a complete body");
			return false;
		}
		Err(_) => return false,
	};

	let Ok(first) = decoded.encode_bytes(version) else {
		return true;
	};

	scratch.extend_from_slice(&first);
	let scratch: &'a [u8] = scratch;
	let (decoded, used) = T::decode_slice(scratch, version).expect("could not decode our own encoding");
	assert_eq!(used, first.len(), "our own encoding left {} bytes", first.len() - used);

	let Ok(second) = decoded.encode_bytes(version) else {
		panic!("could not re-encode what we just encoded");
	};
	assert_eq!(first, second, "encoding is not stable");

	true
}

/// Assert the invariant every path holds once built: its spelling parses back to it under
/// the strict constructor, and so does every run of its leading segments, which is what
/// stats grouping and announce compression derive from it.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn assert_strict(path: &Path) {
	let reparsed = Path::new(path.as_str()).unwrap_or_else(|err| panic!("{path:?} is refused: {err}"));
	assert_eq!(reparsed, *path, "{path:?} did not parse back to itself");
	let count = path.parts().count();
	for n in 0..=count {
		let cut = path.parts().take(n).collect::<Vec<_>>().join("/");
		assert_eq!(Path::new(&cut).ok(), path.head(n), "{path:?} has a wrong head at {n}");
	}
	assert!(path.head(count + 1).is_none(), "{path:?} has a head past its segments");
}

/// The segments of `s` by a byte-at-a-time reading of the escape, independent of
/// [`Path::parts`]: a `\` takes the byte after it, and only a bare `/` separates.
fn escaped_segments(s: &str) -> Vec<String> {
	if s.is_empty() {
		return Vec::new();
	}
	let mut out = vec![String::new()];
	let mut chars = s.chars();
	while let Some(c) = chars.next() {
		let segment = out.last_mut().expect("never empty");
		match c {
			'\\' => {
				segment.push(c);
				segment.extend(chars.next());
			}
			'/' => out.push(String::new()),
			c => segment.push(c),
		}
	}
	out
}

/// Read the input as a moq-lite path, whatever its kind, and hold it to [`assert_strict`].
fn lite_path(data: &[u8], version: lite::Version) {
	if let Ok((path, _)) = Path::decode_slice(data, version) {
		assert_strict(&path);
	}
}

/// Read the input as a namespace tuple and as a Full Track Name, whatever its kind, and
/// hold each path to [`assert_strict`] and the namespace to the wire round trip.
fn ietf_paths(data: &[u8], version: ietf::Version) {
	let form: Form = version.into();
	if let Ok(path) = ietf::namespace::decode_namespace(&mut Decoder::new(data, form)) {
		assert_strict(&path);
		let mut encoded = Vec::new();
		ietf::namespace::encode_namespace(&mut Encoder::new(&mut encoded, form), &path)
			.expect("could not encode a decoded namespace");
		let echo = ietf::namespace::decode_namespace(&mut Decoder::new(&encoded, form))
			.expect("could not decode our own namespace");
		assert_eq!(echo, path, "namespace did not survive a round trip");
	}
	if let Ok((path, _)) = ietf::namespace::decode_track(&mut Decoder::new(data, form)) {
		assert_strict(&path);
	}
}

/// [`roundtrip`] for a datagram body, which runs to the end of its buffer.
fn datagram(data: &[u8], version: lite::Version) -> bool {
	let Ok(decoded) = lite::Datagram::decode(Bytes::copy_from_slice(data), version) else {
		return false;
	};
	if let Ok(first) = decoded.encode_bytes(version) {
		let echo = lite::Datagram::decode(first, version).expect("could not decode our own encoding");
		assert_eq!(echo, decoded, "datagram did not survive a round trip");
	}
	true
}

/// Decode one moq-lite wire object from arbitrary bytes.
///
/// Byte 0 picks the negotiated version, byte 1 the object type, and the rest is the
/// encoding, size prefix included for the types that carry one.
pub fn lite_wire(data: &[u8]) -> bool {
	let [version, kind, rest @ ..] = data else {
		return false;
	};
	let version = LITE_VERSIONS[*version as usize % LITE_VERSIONS.len()];
	let kind = kind % LITE_KINDS;
	lite_path(rest, version);

	macro_rules! check {
		(datagram) => {
			datagram(rest, version)
		};
		($ty:ty, $name:literal, $v:expr) => {
			roundtrip::<$ty, _>(rest, &mut Vec::new(), $v)
		};
	}
	lite_message!(kind, version, check)
}

/// The hop chain a session would decode from `ids`; panics on one it would refuse.
fn hop_chain(ids: impl IntoIterator<Item = u64>) -> Hops {
	Hops::try_from(ids.into_iter().map(crate::Hop::from_wire).collect::<Vec<_>>()).expect("a valid hop chain")
}

/// One announcement on an announce stream, resolved: what the application sees.
///
/// The hop ids are lite-06's hop chain, and the relays a lite-07 claim's chain names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Announced {
	/// ANNOUNCE_START: a route's suffix and wire hop ids, taking the next id.
	Start(Path, Vec<u64>),
	/// ANNOUNCE_UPDATE: a live id's new wire hop ids.
	Update(u64, Vec<u64>),
	/// ANNOUNCE_END: a live id retired.
	End(u64),
}

/// A lite-07 claim whose chain names the relays `chain`.
fn announce_claim(chain: &[u64]) -> crate::route::node::Claim {
	crate::route::relay::Claim {
		item: crate::route::node::Attr { epoch: 0, above: 0 },
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: chain.iter().map(|&id| crate::NodeId::new(id).unwrap()).collect(),
		marked: false,
	}
}

fn announce_version(compress: bool) -> lite::Version {
	match compress {
		true => lite::Version::Lite07,
		false => lite::Version::Lite06,
	}
}

/// One publisher's side of an announce stream: lite-07 with compression, or lite-06
/// literal framing.
pub struct AnnounceWriter {
	version: lite::Version,
	encoder: lite::AnnounceEncoder,
}

impl AnnounceWriter {
	/// A new stream, with nothing live.
	pub fn new(compress: bool) -> Self {
		let version = announce_version(compress);
		Self {
			version,
			encoder: lite::AnnounceEncoder::new(version),
		}
	}

	/// Append one announcement to `data`. An update or end must name a live id.
	pub fn write(&mut self, announced: &Announced, data: &mut Vec<u8>) {
		let routes = self.version.has_routes();
		let msg = match announced {
			Announced::Start(suffix, hops) => {
				let (_, suffix) = self.encoder.start(suffix.clone());
				match routes {
					// A fixed identity, so the bytes stay pinned and match what `js/net` writes.
					true => lite::AnnounceBroadcast::Start {
						suffix,
						identity: "a".parse().unwrap(),
						claim: announce_claim(hops),
					},
					false => lite::AnnounceBroadcast::Active {
						suffix,
						hops: hop_chain(hops.iter().copied()),
						cost: Default::default(),
					},
				}
			}
			Announced::Update(id, hops) if routes => lite::AnnounceBroadcast::Change {
				id: *id,
				claim: announce_claim(hops),
			},
			Announced::Update(id, hops) => lite::AnnounceBroadcast::Update {
				id: *id,
				hops: hop_chain(hops.iter().copied()),
				cost: Default::default(),
			},
			Announced::End(id) => {
				self.encoder.end(*id);
				match routes {
					true => lite::AnnounceBroadcast::End { id: *id, lost: false },
					false => lite::AnnounceBroadcast::EndedId { id: *id },
				}
			}
		};
		msg.encode(&mut Encoder::new(data, self.version.into()), self.version)
			.expect("could not encode an announcement");
	}
}

/// Mark `track` as a copy received from a remote publisher, as a subscriber session does, for
/// the tail bench.
pub fn received(track: &track::Producer) {
	track.received();
}

/// Declare the first group `track`'s live feed serves, as a subscriber session does on a
/// SUBSCRIBE_START, for the tail and ranges benches.
pub fn start_at(track: &mut track::Producer, key: u64) -> crate::Result<()> {
	track.start_at(key)
}

/// `origin` as a session connected to the peer with hop id `peer` serves it, for the
/// viewers bench.
pub fn excluding(origin: crate::origin::Consumer, peer: u64) -> crate::origin::Consumer {
	origin.excluding(crate::Hop::from_wire(peer))
}

/// A fresh identity as a session mints one for a route an older wire delivered, for tests
/// outside the crate that route one without an older session.
pub fn minted_identity() -> crate::Identity {
	crate::identity::minted()
}

/// A peer's wire route: its hop ids, cost, and identity at an epoch, as a session
/// decodes one, for benches and tests that land or update forwarded routes.
///
/// Panics on a chain no session would decode: longer than 32, or naming a non-zero id
/// twice.
pub fn route_info(
	hops: impl IntoIterator<Item = u64>,
	cost: u64,
	identity: Option<(crate::Identity, u64)>,
) -> crate::origin::RouteInfo {
	let info = crate::origin::RouteInfo::new()
		.with_hops(hop_chain(hops))
		.with_cost(cost);
	match identity {
		Some((identity, epoch)) => info.with_identity(identity, epoch),
		None => info,
	}
}

/// An [`Update`](crate::origin::RouteKind::Update) of the route at `prefix` with `cost`, as a
/// consuming cursor yields it, for benches that replay route events.
pub fn route_update(prefix: &str, cost: u64) -> crate::origin::RouteEvent {
	crate::origin::RouteEvent {
		kind: crate::origin::RouteKind::Update,
		announce: announce(prefix, cost),
	}
}

/// The announces a session replays for a burst of route events: each prefix's last active
/// event, in event order. For benches of the replay.
pub fn replay(events: Vec<crate::origin::RouteEvent>) -> Vec<crate::announce::Announce> {
	crate::lite::replay::initial(events)
}

/// A route over `prefix` with `cost`, as an announcement listing reports it, for tests that
/// hand one to code that consumes announcements.
pub fn announce(prefix: &str, cost: u64) -> crate::announce::Announce {
	crate::announce::Announce {
		prefix: crate::Path::new(prefix).unwrap(),
		route: route_info([], cost, None),
	}
}

/// The hop ids a received route traversed, oldest first: crate-private chain state, for
/// tests that check which path a route took.
pub fn route_hops(route: &crate::origin::RouteInfo) -> Vec<u64> {
	route.hops.iter().map(|hop| hop.id()).collect()
}

/// Land a claim with a peer's wire route, as a session does, for the origin bench.
pub fn requests_route(
	origin: &crate::origin::Producer,
	prefix: impl Into<crate::Path>,
	route: crate::origin::RouteInfo,
) -> Result<crate::origin::Claim, crate::Error> {
	origin.forward(prefix, route)
}

/// Replace a peer claim's route in place, as a session does on a route update.
pub fn update_route(dynamic: &crate::origin::Claim, route: crate::origin::RouteInfo) -> Result<(), crate::Error> {
	dynamic.update(route)
}

/// A session's snapshot of its peer's initial announcements, for the synced bench.
/// Drop it to land the snapshot.
pub struct Snapshot(
	#[expect(dead_code, reason = "held for its drop, which lands the snapshot")] crate::model::Snapshot,
);

/// Start a snapshot under `prefix`, as a session requesting announcements there does.
pub fn snapshot(origin: &crate::origin::Producer, prefix: &str) -> Snapshot {
	Snapshot(origin.snapshot(prefix))
}

/// A clock for a route node in a bench, which never fires its timers.
fn route_clock() -> kio::clock::Deadlines {
	kio::clock::Deadlines::new(kio::clock::Instant::now())
}

/// The forwarding node of the relay `relay`.
fn route_id(relay: u64) -> crate::route::NodeName {
	crate::route::NodeName::new(crate::NodeId::new(relay).unwrap())
}

/// A link to a neighbour in `role`.
fn route_port(role: crate::route::relay::Role) -> crate::route::relay::Port {
	crate::route::relay::Port {
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		role,
	}
}

/// A neighbour that forwards nothing, asked for nothing yet.
fn route_leaf() -> crate::route::relay::Port {
	route_port(crate::route::relay::Role::Scoped(Vec::new()))
}

/// A claim at `epoch`, `cost` from its publisher.
fn route_claim(epoch: u64, cost: u64) -> crate::route::node::Claim {
	crate::route::relay::Claim {
		item: crate::route::node::Attr { epoch, above: 0 },
		cost,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	}
}

/// A peer's request for `prefix` alone.
fn route_ask(prefix: Path) -> crate::route::node::Msg {
	crate::route::node::Msg::Ask(crate::route::relay::Edit {
		remove: Vec::new(),
		add: vec![prefix],
	})
}

/// Take everything queued on `streams`, returning how many messages and serve changes
/// there were.
fn route_drain<'a>(streams: impl IntoIterator<Item = &'a crate::route::node::Stream>) -> usize {
	(streams.into_iter())
		.map(|stream| {
			std::iter::from_fn(|| stream.try_wire()).count() + std::iter::from_fn(|| stream.try_serve()).count()
		})
		.sum()
}

/// One origin's lite-07 route node answering announce streams, for the routes bench.
pub struct RouteNode {
	node: crate::route::Node,
	streams: Vec<crate::route::node::Stream>,
	identity: crate::Identity,
}

impl RouteNode {
	/// A node holding `claims` claims of its own under `live/`, answering one session
	/// per prefix in `streams`, each already sent its initial set.
	pub fn new(claims: usize, streams: &[&str]) -> Self {
		let node = crate::route::Node::new(route_id(1), true, route_clock());
		let identity = crate::Identity::random();
		for i in 0..claims {
			let path = Path::new(&format!("live/{i}")).unwrap();
			let live = crate::route::relay::Change::Live(route_claim(0, 0));
			node.own(Default::default(), (path, identity.clone()), live);
		}
		let streams = (streams.iter().enumerate())
			.map(|(i, prefix)| {
				let stream = node.connect(i as u64 + 1, route_leaf()).unwrap();
				stream.recv(route_ask(Path::new(prefix).unwrap())).unwrap();
				stream.flush();
				stream
			})
			.collect();
		let node = Self {
			node,
			streams,
			identity,
		};
		node.drain();
		node
	}

	/// Start or withdraw the node's own claim at `path`.
	pub fn own(&self, path: &str, start: bool) {
		let change = match start {
			true => crate::route::relay::Change::Live(route_claim(0, 0)),
			false => crate::route::relay::Change::Ended,
		};
		let broadcast = (Path::new(path).unwrap(), self.identity.clone());
		self.node.own(Default::default(), broadcast, change);
	}

	/// Take every output queued on the streams, returning how many there were.
	pub fn drain(&self) -> usize {
		route_drain(&self.streams)
	}
}

/// A relay's lite-07 route node hearing one origin's claims on the sessions to it, and
/// telling them to the sessions that ask, for the routes bench.
pub struct RouteRelay {
	// Dropped first: a stream disconnects from its node on drop.
	receive: Vec<crate::route::node::Stream>,
	answer: Vec<crate::route::node::Stream>,
	#[expect(dead_code, reason = "held so the streams keep a node to talk to")]
	node: crate::route::Node,
	identity: crate::Identity,
	claims: usize,
	/// The origin's revision as the first session last heard it.
	rev: u64,
	/// The one-claim changes the first session heard that the second has yet to: each
	/// revision and the claim it changed.
	behind: std::collections::VecDeque<(u64, usize)>,
}

impl RouteRelay {
	/// The origin's identity as the relay hears it.
	const ORIGIN: u64 = 1;

	/// A relay that already heard the origin's `claims` claims under `live/` on each of
	/// `streams` sessions, and told them to each of `answers` sessions.
	fn new(claims: usize, streams: usize, answers: usize) -> Self {
		let node = crate::route::Node::new(route_id(2), true, route_clock());
		let answer = (0..answers as u64)
			.map(|i| {
				let stream = node.connect(i + 1, route_leaf()).unwrap();
				stream.recv(route_ask(Path::empty())).unwrap();
				stream.flush();
				stream
			})
			.collect();
		let identity = crate::Identity::random();
		let rev = claims as u64;
		let origin = route_id(Self::ORIGIN);
		let receive = (0..streams as u64)
			.map(|i| {
				let port = route_port(crate::route::relay::Role::Routing(origin));
				let receive = node.connect(answers as u64 + i + 1, port).unwrap();
				// The peer answered what the node asks it for.
				receive.recv(crate::route::node::Msg::Edited).unwrap();
				let offer = crate::route::relay::Offer {
					path: [crate::route::relay::Hop {
						node: origin,
						session: 0,
					}]
					.into(),
					draining: false,
					priority: i8::MAX,
					cost: 0,
					marked: false,
				};
				let route = crate::route::node::Msg::Route {
					origin,
					offer: Some(offer),
				};
				receive.recv(route).unwrap();
				let changes = (0..claims).map(|i| (i, route_claim(0, 0))).collect();
				Self::hear(&receive, &identity, changes, rev);
				receive
			})
			.collect();
		let relay = Self {
			receive,
			answer,
			node,
			identity,
			claims,
			rev,
			behind: Default::default(),
		};
		relay.drain();
		relay
	}

	/// A relay hearing the origin's `claims` claims on one session.
	pub fn heard(claims: usize) -> Self {
		Self::new(claims, 1, 1)
	}

	/// A relay hearing the origin's `claims` claims on one session and answering
	/// `answers` sessions.
	pub fn held(claims: usize, answers: usize) -> Self {
		Self::new(claims, 1, answers)
	}

	/// A relay hearing the origin's `claims` claims on two sessions, the second `lag`
	/// one-claim changes behind the first.
	pub fn lagging(claims: usize, lag: usize) -> Self {
		let mut relay = Self::new(claims, 2, 1);
		for _ in 0..lag {
			relay.advance();
		}
		relay.drain();
		relay
	}

	/// `stream` hears the origin change the claims `changes` names, up to `rev`.
	fn hear(
		stream: &crate::route::node::Stream,
		identity: &crate::Identity,
		changes: Vec<(usize, crate::route::node::Claim)>,
		rev: u64,
	) {
		let changes = (changes.into_iter())
			.map(|(i, claim)| {
				let path = Path::new(&format!("live/{i}")).unwrap();
				((path, identity.clone()), crate::route::relay::Change::Live(claim))
			})
			.collect();
		let claims = crate::route::node::Msg::Claims {
			origin: route_id(Self::ORIGIN),
			changes,
			floor: rev,
		};
		stream.recv(claims).unwrap();
		stream.flush();
	}

	/// Hear the first `changes` claims change at once, returning how many outputs the
	/// relay queued: what it serves into its origin, and what it tells its sessions.
	pub fn change(&mut self, changes: usize) -> usize {
		self.rev += 1;
		let changes = (0..changes).map(|i| (i, route_claim(0, self.rev))).collect();
		Self::hear(&self.receive[0], &self.identity, changes, self.rev);
		self.drain()
	}

	/// The first claim restarts at another epoch, then back at the one every other
	/// claim shares, the relay confirming each, returning how many outputs it queued.
	pub fn restart(&mut self) -> usize {
		self.confirm(1) + self.confirm(0)
	}

	/// The first claim changes to `epoch`, and the relay confirms serving it.
	fn confirm(&mut self, epoch: u64) -> usize {
		self.rev += 1;
		Self::hear(
			&self.receive[0],
			&self.identity,
			vec![(0, route_claim(epoch, 0))],
			self.rev,
		);
		let serves: Vec<_> = std::iter::from_fn(|| self.receive[0].try_serve()).collect();
		for serve in &serves {
			if let crate::route::node::Output::Serve {
				origin, path, identity, ..
			} = serve
			{
				self.receive[0].serving(*origin, &(path.clone(), identity.clone()), true);
			}
		}
		serves.len() + self.drain()
	}

	/// The first session hears the origin's next revision, which changes one claim.
	fn advance(&mut self) {
		self.rev += 1;
		let i = self.rev as usize % self.claims;
		let changes = vec![(i, route_claim(0, self.rev))];
		Self::hear(&self.receive[0], &self.identity, changes, self.rev);
		self.behind.push_back((self.rev, i));
	}

	/// Each session hears its next one-claim change, the second still lagging, returning
	/// how many outputs the relay queued.
	pub fn step(&mut self) -> usize {
		self.advance();
		let (rev, i) = self.behind.pop_front().expect("the second session lags");
		Self::hear(&self.receive[1], &self.identity, vec![(i, route_claim(0, rev))], rev);
		self.drain()
	}

	fn drain(&self) -> usize {
		route_drain(self.receive.iter().chain(&self.answer))
	}
}

/// A lite-07 route node asking one peer for many prefixes, as a viewer session holding
/// many announce prefixes does, for the routes bench.
pub struct RouteFollower {
	#[expect(dead_code, reason = "held so the stream keeps a node to talk to")]
	node: crate::route::Node,
	stream: crate::route::node::Stream,
	identity: crate::Identity,
	prefixes: usize,
	claims: usize,
	/// The next prefix [`Self::refollow`] replaces.
	next: usize,
}

impl RouteFollower {
	/// A node asking for `prefixes` prefixes `live/{k}`, each holding `claims` claims.
	pub fn new(prefixes: usize, claims: usize) -> Self {
		let node = crate::route::Node::new(route_id(2), true, route_clock());
		let stream = node.connect(1, route_leaf()).unwrap();
		let follower = Self {
			node,
			stream,
			identity: crate::Identity::random(),
			prefixes,
			claims,
			next: 0,
		};
		for k in 0..prefixes {
			follower.follow(k);
		}
		follower.drain();
		follower
	}

	fn prefix(k: usize) -> Path {
		Path::new(&format!("live/{k}")).unwrap()
	}

	/// Ask for prefix `k`, which the peer answers with its initial set.
	fn follow(&self, k: usize) {
		let prefix = Self::prefix(k);
		let edit = crate::route::relay::Edit {
			remove: Vec::new(),
			add: vec![prefix.clone()],
		};
		self.stream.ask(edit).unwrap();
		self.stream.recv(crate::route::node::Msg::Edited).unwrap();
		let changes = (0..self.claims)
			.map(|j| {
				let path = Path::new(&format!("live/{k}/{j}")).unwrap();
				let live = crate::route::relay::Change::Live(route_claim(0, 0));
				((path, self.identity.clone()), live)
			})
			.collect();
		let announce = crate::route::node::Msg::Announce { changes };
		self.stream.recv(announce).unwrap();
		self.stream.recv(crate::route::node::Msg::Synced(prefix)).unwrap();
		self.stream.flush();
	}

	/// Stop asking for one prefix and ask for it again, returning how many outputs the
	/// node queued.
	pub fn refollow(&mut self) -> usize {
		let k = self.next % self.prefixes;
		self.next += 1;
		let edit = crate::route::relay::Edit {
			remove: vec![Self::prefix(k)],
			add: Vec::new(),
		};
		self.stream.ask(edit).unwrap();
		// Answered first, so the node lets go of the prefix before hearing it again.
		self.stream.recv(crate::route::node::Msg::Edited).unwrap();
		self.stream.flush();
		self.follow(k);
		self.drain()
	}

	/// Close the session.
	pub fn teardown(self) {
		drop(self.stream);
	}

	fn drain(&self) -> usize {
		route_drain([&self.stream])
	}
}

/// One origin's lite-07 route node answering a stream that asks for many prefixes beneath the
/// same claims, for the routes bench.
pub struct RouteAsker {
	// Dropped first: a stream disconnects from its node on drop.
	stream: crate::route::node::Stream,
	/// Another relay, which claims what the node's own first claim does, dearer.
	far: crate::route::node::Stream,
	node: crate::route::Node,
	identities: Vec<crate::Identity>,
	/// Bumped by each change, so none repeats the last.
	rev: u64,
}

impl RouteAsker {
	/// The far relay's identity, and the least it charges.
	const FAR: u64 = 9;
	const DEARER: u64 = 1 << 32;

	/// A node holding `claims` claims of its own at one path, each of its own identity, whose
	/// stream asks for nothing yet.
	pub fn new(claims: usize) -> Self {
		let node = crate::route::Node::new(route_id(1), true, route_clock());
		let identities: Vec<_> = (0..claims).map(|_| crate::Identity::random()).collect();
		let far = route_id(Self::FAR);
		let port = route_port(crate::route::relay::Role::Routing(far));
		let relay = node.connect(1, port).unwrap();
		relay.recv(crate::route::node::Msg::Edited).unwrap();
		let hop = crate::route::relay::Hop { node: far, session: 0 };
		let offer = crate::route::relay::Offer {
			path: [hop].into(),
			draining: false,
			priority: i8::MAX,
			cost: 0,
			marked: false,
		};
		let route = crate::route::node::Msg::Route {
			origin: far,
			offer: Some(offer),
		};
		relay.recv(route).unwrap();
		let stream = node.connect(2, route_leaf()).unwrap();
		let mut asker = Self {
			stream,
			far: relay,
			node,
			identities,
			rev: 0,
		};
		for claim in 0..claims {
			asker.own(claim);
		}
		asker.outbid();
		asker
	}

	fn above() -> Path {
		Path::new("room/live").unwrap()
	}

	/// The node's own claim `claim` changes.
	fn own(&mut self, claim: usize) {
		self.rev += 1;
		let live = crate::route::relay::Change::Live(route_claim(0, self.rev));
		let broadcast = (Self::above(), self.identities[claim].clone());
		self.node.own(Default::default(), broadcast, live);
	}

	/// The stream asks for `prefixes` prefixes beneath every claim and reads what answers it,
	/// returning how many messages did.
	pub fn ask(&mut self, prefixes: usize) -> usize {
		let add = (0..prefixes).map(|i| Path::new(&format!("room/live/{i}")).unwrap());
		let edit = crate::route::relay::Edit {
			remove: Vec::new(),
			add: add.collect(),
		};
		self.stream.recv(crate::route::node::Msg::Ask(edit)).unwrap();
		self.stream.flush();
		route_drain([&self.stream])
	}

	/// The node's first claim changes, returning how many messages tell the stream so.
	pub fn reclaim(&mut self) -> usize {
		self.own(0);
		route_drain([&self.far]);
		route_drain([&self.stream])
	}

	/// The far relay's claim of the first broadcast changes, returning how many messages tell the
	/// stream so.
	pub fn outbid(&mut self) -> usize {
		self.rev += 1;
		let live = crate::route::relay::Change::Live(route_claim(0, Self::DEARER + self.rev));
		let claims = crate::route::node::Msg::Claims {
			origin: route_id(Self::FAR),
			changes: vec![((Self::above(), self.identities[0].clone()), live)],
			floor: self.rev,
		};
		self.far.recv(claims).unwrap();
		self.far.flush();
		route_drain([&self.far]);
		route_drain([&self.stream])
	}

	/// Close the stream.
	pub fn leave(self) {
		drop(self.stream);
	}
}

/// What a client session fed into an origin hears it should ask its peer about, for
/// the interests bench.
pub struct Interests(crate::model::Interests);

/// Register as a client session fed into `origin` does.
pub fn interests(origin: &crate::origin::Producer) -> Interests {
	Interests(origin.interests())
}

impl Interests {
	/// Take every change heard so far, returning how many there were.
	pub fn drain(&self) -> usize {
		let mut changes = 0;
		while let std::task::Poll::Ready(Some(_)) = self.0.poll_next(&kio::Waiter::noop()) {
			changes += 1;
		}
		changes
	}
}

/// One session's announcement streams, all watching one prefix, for the feeds bench.
pub struct Feeds(Vec<crate::origin::Feed>);

/// Open `streams` streams of one session, each watching everything in `origin`.
pub fn feeds(origin: &crate::origin::Consumer, streams: usize) -> Feeds {
	let feeds = crate::origin::Feeds::default();
	let open = |_| {
		let key = crate::origin::FeedKey {
			prefix: crate::Path::empty(),
			exclude: crate::Hop::UNKNOWN,
			hidden: false,
		};
		feeds.open(key, origin)
	};
	Feeds((0..streams).map(open).collect())
}

impl Feeds {
	/// Have every stream take what it has not heard, returning how many changes that was.
	pub fn drain(&mut self) -> usize {
		self.0
			.iter_mut()
			.map(|feed| std::iter::from_fn(|| feed.try_next()).count())
			.sum()
	}
}

/// Add `n` publisher-side payload bytes on `(path, tier)`, creating the entry
/// when the path is tracked. The stats producer bench marks a share of held
/// paths changed this way, without a media frame. A later [`crate::stats::Registry::report`]
/// drops the entry unless some guard still holds it.
pub fn bump_publisher_bytes(
	registry: &crate::stats::Registry,
	path: impl Into<crate::Path>,
	tier: &crate::stats::Tier,
	n: u64,
) {
	registry.bump_publisher_bytes(path, tier, n);
}

/// A probe target as its session follows it, for the bandwidth bench.
pub struct ProbeTarget(crate::bandwidth::Target);

impl ProbeTarget {
	/// Follow `allocator`'s target.
	pub fn new(allocator: &crate::bandwidth::Allocator) -> Self {
		Self(allocator.target())
	}

	/// Follow `viewers`' target, as the session sending it as PROBE does.
	pub fn viewers(viewers: &crate::bandwidth::Viewers) -> Self {
		Self(viewers.target())
	}

	/// The target in bits per second once it moved, without parking.
	pub fn poll(&mut self) -> Option<u64> {
		match self.0.poll_changed(&kio::Waiter::noop()) {
			std::task::Poll::Ready(target) => Some(target.as_bps()),
			std::task::Poll::Pending => None,
		}
	}
}

/// Subscribe `track` as a session serving `allocator`'s connection does, so the allocator
/// counts the subscription as its own reader, for the bandwidth bench.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub fn watch(track: &crate::track::Producer, allocator: &crate::bandwidth::Allocator) -> crate::track::Subscriber {
	let scope = crate::stats::Session::default()
		.with_audience(allocator.audience())
		.egress(crate::Path::default());
	let pending = track.consume().with_stats(scope).subscribe(None).into_inner();
	match pending.poll_ok(&kio::Waiter::noop()) {
		std::task::Poll::Ready(Ok(subscriber)) => subscriber,
		_ => panic!("a local track resolves at once"),
	}
}

/// A payload-byte meter for the stats write-path benchmark.
pub struct Meter(crate::stats::Meter);

impl Meter {
	/// Add publisher-side payload bytes.
	pub fn bytes(&self, n: u64) {
		self.0.bytes(n);
	}
}

/// Build a session-local payload meter without exposing the model's private stats carriers.
pub fn session_meter(registry: &crate::stats::Registry, tier: crate::stats::Tier, label: &str, path: &str) -> Meter {
	let session = registry
		.tier(tier)
		.session(crate::stats::SessionInfo::new(Path::new(label).expect("label fits")));
	Meter(session.egress(Path::new(path).expect("path fits")).meter())
}

/// Build a session-local payload meter narrowed to the track `name`, as a session's egress
/// lookup of a track hands out.
pub fn track_meter(
	registry: &crate::stats::Registry,
	tier: crate::stats::Tier,
	label: &str,
	path: &str,
	name: &str,
) -> Meter {
	let session = registry
		.tier(tier)
		.session(crate::stats::SessionInfo::new(Path::new(label).expect("label fits")));
	Meter(session.egress(Path::new(path).expect("path fits")).track(name).meter())
}

/// Build the original per-path-only payload meter as the benchmark baseline.
pub fn path_meter(registry: &crate::stats::Registry, tier: &crate::stats::Tier, path: &str) -> Meter {
	Meter(registry.publisher_meter(Path::new(path).expect("path fits"), tier))
}

/// Encode `announced` as a fresh [`AnnounceWriter`] stream.
pub fn encode_announces(announced: &[Announced], compress: bool) -> Vec<u8> {
	let mut writer = AnnounceWriter::new(compress);
	let mut data = Vec::new();
	for announced in announced {
		writer.write(announced, &mut data);
	}
	data
}

/// Decode and resolve an announce stream, as [`encode_announces`] writes it, stopping
/// at the first message that fails to decode or resolve, where a subscriber closes the
/// session, or that it refuses.
pub fn decode_announces(data: &[u8], compress: bool) -> Vec<Announced> {
	let version = announce_version(compress);
	resolve_announces(data, version, false).0
}

fn resolve_announces(input: &[u8], version: lite::Version, endpoint: bool) -> (Vec<Announced>, usize) {
	let mut data = Decoder::new(input, version.into());
	let mut consumed = 0;
	let mut decoder = lite::AnnounceDecoder::default();
	let mut resolved = Vec::new();
	while let Ok(msg) = lite::AnnounceBroadcast::decode(&mut data, version) {
		let next = input.len() - data.remaining();
		if endpoint && lite::AnnounceBroadcast::routing(&input[consumed..], version) {
			break;
		}
		let announced = match msg {
			lite::AnnounceBroadcast::Active { suffix, hops, .. } => decoder
				.start(Some(suffix))
				.and_then(|suffix| suffix.ok_or(crate::Error::ProtocolViolation))
				.map(|suffix| Announced::Start(suffix, hops.into_ids())),
			lite::AnnounceBroadcast::Start { suffix, claim, .. } => decoder
				.start(Some(suffix))
				.and_then(|suffix| suffix.ok_or(crate::Error::ProtocolViolation))
				.map(|suffix| Announced::Start(suffix, claim.chain.into_iter().map(crate::NodeId::get).collect())),
			lite::AnnounceBroadcast::Change { id, claim } => decoder
				.get(id)
				.map(|_| Announced::Update(id, claim.chain.into_iter().map(crate::NodeId::get).collect())),
			lite::AnnounceBroadcast::End { id, .. } => decoder.end(id).map(|_| Announced::End(id)),
			lite::AnnounceBroadcast::Update { id, hops, .. } => {
				decoder.get(id).map(|_| Announced::Update(id, hops.into_ids()))
			}
			lite::AnnounceBroadcast::EndedId { id } => decoder.end(id).map(|_| Announced::End(id)),
			_ => {
				consumed = next;
				continue;
			}
		};
		let Ok(announced) = announced else {
			break;
		};
		consumed = next;
		resolved.push(announced);
	}
	(resolved, consumed)
}

/// Encode a moq-transport NAMESPACE message for each of `paths`.
pub fn encode_namespaces(paths: &[Path]) -> Vec<u8> {
	let mut data = Vec::new();
	let w = &mut Encoder::new(&mut data, BENCH_IETF.into());
	for path in paths {
		let msg = ietf::Namespace {
			suffix: path.clone(),
			params: None,
		};
		msg.encode(w, BENCH_IETF).expect("a namespace that fits");
	}
	data
}

/// Decode the NAMESPACE messages [`encode_namespaces`] wrote.
pub fn decode_namespaces(data: &[u8]) -> Vec<Path> {
	let r = &mut Decoder::new(data, BENCH_IETF.into());
	let mut paths = Vec::new();
	while !r.is_empty() {
		paths.push(ietf::Namespace::decode(r, BENCH_IETF).expect("our own encoding").suffix);
	}
	paths
}

/// A varint-heavy lite wire object, as the varint bench times it: what a publisher
/// pays per frame, per group, and per request.
#[derive(Clone, Copy, Debug)]
pub enum LiteSample {
	/// A 30 fps video group's FRAME headers: a zigzag timestamp delta in microseconds and
	/// a size, 60 of them, led by a 60 KB keyframe. Payloads are left out.
	Video,
	/// A 50 Hz Opus group's FRAME headers: 50 of 20 ms and 160 bytes.
	Audio,
	/// A GROUP header, well into a long-running track.
	Group,
	/// A SUBSCRIBE for a track, the way a player opens one.
	Subscribe,
	/// A datagram's header, with an empty payload.
	Datagram,
	/// A SETUP declaring a probe level, a cost, and a random Hop ID.
	Setup,
}

impl LiteSample {
	/// Every sample, in the order the bench reports them.
	pub const ALL: [Self; 6] = [
		Self::Video,
		Self::Audio,
		Self::Group,
		Self::Subscribe,
		Self::Datagram,
		Self::Setup,
	];

	/// The FRAME headers for [`Self::Video`] and [`Self::Audio`], as (delta, size) pairs.
	fn frames(self) -> Vec<(i64, u64)> {
		match self {
			Self::Video => (0..60)
				.map(|n| match n {
					0 => (0, 60_000),
					n if n % 10 == 0 => (33_333, 17_000),
					_ => (33_333, 8_000),
				})
				.collect(),
			Self::Audio => (0..50).map(|n| (if n == 0 { 0 } else { 20_000 }, 160)).collect(),
			_ => Vec::new(),
		}
	}

	/// Encode this sample at `version`, which must be a moq-lite version.
	pub fn encode(self, version: crate::Version) -> Vec<u8> {
		let version = lite::Version::try_from(version).expect("a moq-lite version");
		let mut buf = Vec::new();
		let w = &mut Encoder::new(&mut buf, version.into());
		match self {
			Self::Video | Self::Audio => {
				for (delta, size) in self.frames() {
					let wire = match version.has_group_end() {
						true => delta as u64,
						false => varint::zigzag(delta),
					};
					if version.has_length_first() {
						w.varint(size + 1).unwrap();
						w.varint(wire).unwrap();
					} else {
						w.varint(wire).unwrap();
						w.varint(size).unwrap();
					}
				}
			}
			Self::Group => lite::Group {
				subscribe: 3,
				key: 1_234,
				frame_start: 0,
			}
			.encode(w, version)
			.unwrap(),
			Self::Subscribe => lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 3,
				broadcast: Path::from_static("room/alice"),
				track: "video".into(),
				priority: 2,
				max_delay: Some(std::time::Duration::from_secs(10)),
				ranges: vec![lite::Range::OPEN],
				meta: false,
				continues: None,
			}
			.encode(w, version)
			.unwrap(),
			Self::Datagram => lite::Datagram {
				subscribe: 3,
				sequence: Some(1_234),
				timestamp: 1_234_567_890,
				payload: bytes::Bytes::new(),
			}
			.encode(w, version)
			.unwrap(),
			Self::Setup => lite::Setup {
				probe: lite::ProbeLevel::Report,
				cost: Some(1),
				hop: Some(crate::Hop::new(0x1d_2c3b_4a59_6877).unwrap()),
				..Default::default()
			}
			.encode(w, version)
			.unwrap(),
		}
		buf
	}

	/// Decode what [`Self::encode`] wrote at `version`, returning how many objects it read.
	pub fn decode(self, version: crate::Version, data: &[u8]) -> usize {
		let version = lite::Version::try_from(version).expect("a moq-lite version");
		let r = &mut Decoder::new(data, version.into());
		match self {
			Self::Video | Self::Audio => {
				let mut frames = 0;
				while !r.is_empty() {
					r.varint().unwrap();
					r.varint().unwrap();
					frames += 1;
				}
				frames
			}
			Self::Group => lite::Group::decode(r, version).map(|_| 1).unwrap(),
			Self::Subscribe => lite::Subscribe::decode(r, version).map(|_| 1).unwrap(),
			Self::Datagram => lite::Datagram::decode(bytes::Bytes::copy_from_slice(data), version)
				.map(|_| 1)
				.unwrap(),
			Self::Setup => lite::Setup::decode(r, version).map(|_| 1).unwrap(),
		}
	}
}

/// Feed a lite-07 announce stream through the stateful decoder, then check that our
/// encoder's compression of what it resolved reads back as the same announcements.
///
/// Returns whether anything resolved.
pub fn announce_stream(data: &[u8]) -> bool {
	let resolved = decode_announces(data, true);
	for announced in &resolved {
		if let Announced::Start(suffix, _) = announced {
			assert_strict(suffix);
		}
	}
	let echo = decode_announces(&encode_announces(&resolved, true), true);
	assert_eq!(echo, resolved, "compression did not survive a round trip");
	!resolved.is_empty()
}

/// Decode one IETF moq-transport wire object from arbitrary bytes.
///
/// Byte 0 picks the negotiated draft, byte 1 the object type, and the rest is the
/// encoding, size prefix included for the types that carry one.
pub fn ietf_wire(data: &[u8]) -> bool {
	let [version, kind, rest @ ..] = data else {
		return false;
	};
	let version = ietf_version(*version);
	let kind = kind % IETF_KINDS;
	ietf_paths(rest, version);

	macro_rules! check {
		(setup) => {
			setup::<crate::setup::Setup>(rest, &mut Vec::new(), version, |setup| &setup.parameters)
		};
		($ty:ty, $name:literal, $v:expr) => {
			roundtrip::<$ty, _>(rest, &mut Vec::new(), $v)
		};
	}
	ietf_message!(kind, version, check)
}

/// [`roundtrip`] for a SETUP envelope, plus the Setup Options inside it read the way a
/// session reads them.
///
/// A server may not send PATH or AUTHORITY but is otherwise held to the same options, so
/// any block a client accepts from its server, a server accepts from its client.
fn setup<'a, T>(data: &'a [u8], scratch: &'a mut Vec<u8>, version: ietf::Version, parameters: fn(&T) -> &Bytes) -> bool
where
	T: Decode<'a, crate::Version> + Encode<crate::Version>,
{
	let outer = crate::Version::ietf(version);
	if let Ok((message, _)) = T::decode_slice(data, outer) {
		let parameters = parameters(&message);
		if ietf::decode_peer_setup(parameters, version, true).is_ok() {
			assert!(
				ietf::decode_peer_setup(parameters, version, false).is_ok(),
				"a server's Setup Options are refused from a client"
			);
		}
	}
	roundtrip::<T, _>(data, scratch, outer)
}

/// Decode a varint with whichever codec the selected version uses.
///
/// Byte 0 picks the version, which is the whole point: lite-01 to lite-06 use the QUIC
/// two-bit length tag, while lite-07 and the moq-transport drafts count leading ones, and
/// the two disagree about which byte keys are even legal.
///
/// The leading-ones form spans the full `u64`, while the QUIC form stops at
/// `2^62 - 1`; a value always re-encodes in the form it was read in.
pub fn varint(data: &[u8]) -> bool {
	let Some((&selector, rest)) = data.split_first() else {
		return false;
	};

	// Half the space to each family, so both codecs get exercised.
	let version = varint_version(selector);

	let Ok(value) = Decoder::new(rest, version.into()).varint() else {
		return false;
	};

	// Zigzag is a bijection on top of the wire value, so it must round-trip.
	let signed = varint::unzigzag(value);
	assert_eq!(varint::zigzag(signed), value, "zigzag is not its own inverse");

	let mut encoded = Vec::new();
	Encoder::new(&mut encoded, version.into())
		.varint(value)
		.expect("a varint re-encodes in the form it was read in");
	let mut echo = Decoder::new(&encoded, version.into());
	let again = echo.varint().expect("could not decode our own encoding");
	assert!(echo.is_empty(), "our own encoding left {} bytes", echo.remaining());
	assert_eq!(value, again, "varint did not survive a round trip");

	true
}

fn varint_version(selector: u8) -> crate::Version {
	match selector % 2 {
		0 => LITE_VERSIONS[(selector as usize / 2) % LITE_VERSIONS.len()].into(),
		_ => ietf_version(selector / 2).into(),
	}
}

/// A fixed mix of control and data-stream messages, for the codec benchmark.
///
/// Encoding appends every message to a buffer; decoding reads them back in the same
/// order. The mix leans on the messages every subscription pays for.
pub struct Messages {
	lite_subscribe: lite::Subscribe<'static>,
	lite_update: lite::SubscribeUpdate,
	lite_start: lite::SubscribeResponse,
	lite_info: lite::TrackInfo,
	lite_group: lite::Group,
	ietf_subscribe: ietf::Subscribe<'static>,
	ietf_ok: ietf::SubscribeOk,
	ietf_group: ietf::GroupHeader,
}

impl Default for Messages {
	fn default() -> Self {
		use std::time::Duration;

		Self {
			lite_subscribe: lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 7,
				broadcast: Path::from_static("room/alice"),
				track: "video".into(),
				priority: 3,
				max_delay: Some(Duration::from_millis(500)),
				ranges: vec![lite::Range {
					start: Some(lite::Anchor::Absolute(crate::track::Position::group(1_000))),
					end: None,
					..lite::Range::OPEN
				}],
				meta: false,
				continues: None,
			},
			lite_update: lite::SubscribeUpdate {
				wanted_group: None,
				order: crate::track::Order::Descending,
				priority: 4,
				max_delay: Some(Duration::from_millis(500)),
				// Lite-06, the bench's version, restates the ranges.
				ranges: lite::RangeEdit::Replace(vec![lite::Range {
					start: Some(lite::Anchor::Absolute(crate::track::Position::group(1_000))),
					end: Some(lite::Anchor::Absolute(crate::track::Position::group(2_001))),
					..lite::Range::OPEN
				}]),
			},
			lite_start: lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(1_234),
				largest: lite::Edge::Unknown,
			}),
			lite_info: lite::TrackInfo {
				refresh: crate::track::Refresh::default(),
				priority: 1,
				max_age: Some(Duration::from_secs(10)),
				timescale: Some(crate::Timescale::MICRO),
				compression: crate::track::Compression::None,
			},
			lite_group: lite::Group {
				subscribe: 7,
				key: 123_456,
				frame_start: 0,
			},
			ietf_subscribe: ietf::Subscribe {
				new_group: None,
				request_id: ietf::RequestId(2),
				track_namespace: Path::from_static("room/alice"),
				track_name: "video".into(),
				subscriber_priority: 128,
				group_order: ietf::GroupOrder::Descending,
				filter: ietf::Filter::NextObject,
				fill: None,
				properties_wanted: false,
				forward: true,
				rendezvous: false,
				range_filters: false,
				authorization_token: None,
			},
			ietf_ok: ietf::SubscribeOk {
				track_alias: 5,
				largest: Some(ietf::Location {
					group: 1_000,
					object: 3,
				}),
				properties: Default::default(),
			},
			ietf_group: ietf::GroupHeader {
				track_alias: 5,
				group_id: 1_000,
				sub_group_id: 0,
				publisher_priority: 128,
				flags: Default::default(),
			},
		}
	}
}

/// The moq-lite version the [`Messages`] mix is encoded at.
const BENCH_LITE: lite::Version = lite::Version::Lite06;

/// The moq-transport draft the [`Messages`] mix is encoded at: a leading-ones varint draft.
const BENCH_IETF: ietf::Version = ietf::Version::Draft22;

impl Messages {
	/// Append the moq-lite messages to `out`.
	pub fn encode_lite(&self, out: &mut Vec<u8>) {
		let v = BENCH_LITE;
		let w = &mut Encoder::new(out, v.into());
		self.lite_subscribe.encode(w, v).unwrap();
		self.lite_update.encode(w, v).unwrap();
		self.lite_start.encode(w, v).unwrap();
		self.lite_info.encode(w, v).unwrap();
		self.lite_group.encode(w, v).unwrap();
	}

	/// Decode what [`Self::encode_lite`] wrote.
	pub fn decode_lite(&self, data: &[u8]) {
		let v = BENCH_LITE;
		let r = &mut Decoder::new(data, v.into());
		lite::Subscribe::decode(r, v).unwrap();
		lite::SubscribeUpdate::decode(r, v).unwrap();
		lite::SubscribeResponse::decode(r, v).unwrap();
		lite::TrackInfo::decode(r, v).unwrap();
		lite::Group::decode(r, v).unwrap();
		assert!(r.is_empty());
	}

	/// Append the moq-transport messages to `out`.
	pub fn encode_ietf(&self, out: &mut Vec<u8>) {
		let v = BENCH_IETF;
		let w = &mut Encoder::new(out, v.into());
		self.ietf_subscribe.encode(w, v).unwrap();
		self.ietf_ok.encode(w, v).unwrap();
		self.ietf_group.encode(w, v).unwrap();
	}

	/// Decode what [`Self::encode_ietf`] wrote.
	pub fn decode_ietf(&self, data: &[u8]) {
		let v = BENCH_IETF;
		let r = &mut Decoder::new(data, v.into());
		ietf::Subscribe::decode(r, v).unwrap();
		ietf::SubscribeOk::decode(r, v).unwrap();
		ietf::GroupHeader::decode(r, v).unwrap();
		assert!(r.is_empty());
	}
}

/// The varint form of moq-lite (`ietf == false`) or of a leading-ones moq-transport draft.
fn bench_form(ietf: bool) -> Form {
	match ietf {
		false => BENCH_LITE.into(),
		true => BENCH_IETF.into(),
	}
}

/// Append `values` as varints in the wire form of moq-lite (`ietf == false`) or of a
/// leading-ones moq-transport draft.
pub fn encode_varints(values: &[u64], ietf: bool, out: &mut Vec<u8>) {
	let mut w = Encoder::new(out, bench_form(ietf));
	for value in values {
		w.varint(*value).unwrap();
	}
}

/// Sum the varints [`encode_varints`] wrote.
pub fn decode_varints(data: &[u8], ietf: bool) -> u64 {
	let mut r = Decoder::new(data, bench_form(ietf));
	let mut sum = 0u64;
	while !r.is_empty() {
		sum = sum.wrapping_add(r.varint().unwrap());
	}
	sum
}

/// Decode one broadcast path as moq-lite carries it (`ietf == false`), a string, or as
/// a moq-transport namespace tuple.
pub fn decode_path(data: &[u8], ietf: bool) -> Path {
	let r = &mut Decoder::new(data, bench_form(ietf));
	let path = match ietf {
		false => Path::decode(r, BENCH_LITE).unwrap(),
		true => ietf::namespace::decode_namespace(r).unwrap(),
	};
	assert!(r.is_empty());
	path
}

/// Append `path` as moq-lite carries it (`ietf == false`), a string, or as a
/// moq-transport namespace tuple.
pub fn encode_path(path: &Path, ietf: bool, out: &mut Vec<u8>) {
	let w = &mut Encoder::new(out, bench_form(ietf));
	match ietf {
		false => path.encode(w, BENCH_LITE).unwrap(),
		true => ietf::namespace::encode_namespace(w, path).unwrap(),
	}
}

/// Append a SUBSCRIBE for `track` in `broadcast`, as moq-lite (`ietf == false`) or
/// moq-transport carries it.
pub fn encode_subscribe(broadcast: &Path, track: &str, ietf: bool, out: &mut Vec<u8>) {
	let w = &mut Encoder::new(out, bench_form(ietf));
	match ietf {
		false => lite::Subscribe {
			id: 0,
			broadcast: broadcast.clone(),
			identity: None,
			node: None,
			track: track.into(),
			priority: 0,
			max_delay: Some(std::time::Duration::ZERO),
			ranges: vec![lite::Range::OPEN],
			order: track::Order::Descending,
			meta: false,
			continues: None,
		}
		.encode(w, BENCH_LITE)
		.unwrap(),
		true => ietf::Subscribe {
			request_id: ietf::RequestId(0),
			track_namespace: broadcast.clone(),
			track_name: track.into(),
			subscriber_priority: 128,
			group_order: ietf::GroupOrder::Descending,
			filter: ietf::Filter::NextObject,
			fill: None,
			properties_wanted: true,
			forward: true,
			rendezvous: false,
			range_filters: false,
			authorization_token: None,
			new_group: None,
		}
		.encode(w, BENCH_IETF)
		.unwrap(),
	}
}

/// Decode the SUBSCRIBE [`encode_subscribe`] wrote, as a lookup would: its broadcast,
/// and the length of its track name.
pub fn decode_subscribe(data: &[u8], ietf: bool) -> (Path, usize) {
	let r = &mut Decoder::new(data, bench_form(ietf));
	let decoded = match ietf {
		false => {
			let msg = lite::Subscribe::decode(r, BENCH_LITE).unwrap();
			(msg.broadcast, msg.track.len())
		}
		true => {
			let msg = ietf::Subscribe::decode(r, BENCH_IETF).unwrap();
			(msg.track_namespace, msg.track_name.len())
		}
	};
	assert!(r.is_empty());
	decoded
}

/// Exercise the [`Path`] invariants against arbitrary text.
///
/// The input is UTF-8, split at the first newline into a target path and a base. The
/// base doubles as a prefix and as a relative reference, so one input drives prefix
/// matching, joining, and the [`Path::relative`] / [`Path::resolve`] inverse pair.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub fn path(data: &[u8]) -> bool {
	let Ok(text) = std::str::from_utf8(data) else {
		return false;
	};

	let (target, base) = text.split_once('\n').unwrap_or((text, ""));

	// A spelling is refused exactly when it is over the limit, has a `\` escaping anything but
	// `\` or `/`, or has an empty segment, so each path has one spelling.
	let paired = |segment: &str| {
		let mut bytes = segment.bytes();
		while let Some(b) = bytes.next() {
			if b == b'\\' && !matches!(bytes.next(), Some(b'\\' | b'/')) {
				return false;
			}
		}
		true
	};
	for s in [target, base] {
		let expected = if s.len() > Path::MAX_BYTES {
			Err(crate::path::Error::TooLong)
		} else if escaped_segments(s).iter().any(|segment| !paired(segment)) {
			Err(crate::path::Error::InvalidEscape)
		} else if escaped_segments(s).iter().any(String::is_empty)
			// TEMPORARY MIGRATION, delete at the next version cut: the previous release splits at
			// every `/`, escaped or not, so a `/` doubled or at the end is refused even after a `\`.
			|| s.ends_with('/')
			|| s.contains("//")
		{
			Err(crate::path::Error::EmptySegment)
		} else if escaped_segments(s).len() > Path::MAX_PARTS && !s.is_empty() {
			Err(crate::path::Error::TooDeep)
		} else {
			Ok(())
		};
		assert_eq!(Path::new(s).map(|_| ()), expected, "{s:?} was judged wrongly");
	}
	let (Ok(target), Ok(base)) = (Path::new(target), Path::new(base)) else {
		return true;
	};

	// A path's own spelling parses back to it, or every path that made a round trip
	// through the wire would drift.
	assert_strict(&target);
	assert_eq!(target.parts().collect::<Vec<_>>().join("/"), target.as_str());

	// The walk splits where the escape says, from either end, and each segment's content
	// escapes back to the segment.
	let segments = escaped_segments(target.as_str());
	assert_eq!(target.parts().collect::<Vec<_>>(), segments, "{target:?} split wrongly");
	assert!(
		target.parts().rev().eq(segments.iter().rev()),
		"{target:?} split wrongly from the back"
	);
	for segment in &segments {
		let content = crate::path::unescape(segment);
		assert_eq!(&content.replace('\\', r"\\").replace('/', r"\/"), segment);
	}
	assert_eq!(
		target.is_hidden(),
		segments
			.iter()
			.any(|segment| crate::path::unescape(segment).starts_with('.')),
		"{target:?} hid wrongly"
	);

	// A prefix is a prefix whichever way you ask.
	assert_eq!(
		target.has_prefix(&base),
		target.strip_prefix(&base).is_some(),
		"has_prefix and strip_prefix disagree"
	);
	if let Some(rest) = target.strip_prefix(&base) {
		assert_eq!(base.join(&rest), Ok(target.clone()), "strip_prefix did not invert join");
	}

	// Joining descends, so the result is always under what it started from, and fails
	// only past the limit.
	match target.join(&base) {
		Ok(joined) => assert!(joined.has_prefix(&target), "join escaped its base"),
		Err(_) => assert!(
			target.len() + 1 + base.len() > Path::MAX_BYTES
				|| target.parts().count() + base.parts().count() > Path::MAX_PARTS,
			"a join within the limit failed"
		),
	}

	// `relative` is documented as the inverse of `resolve`, and as never walking above
	// the root, so `try_resolve` has to accept whatever it produces.
	if let Some(rel) = target.relative(&base) {
		assert_eq!(
			base.resolve(&rel),
			Ok(target.clone()),
			"relative did not invert resolve"
		);
		assert_eq!(
			base.try_resolve(&rel),
			Some(target.clone()),
			"relative escaped the root"
		);
	}

	// Resolving arbitrary references must stay inside the clamped/unclamped contract:
	// `try_resolve` only refuses by walking above the root, so whenever it answers, it
	// answers the same as `resolve`.
	// Dropping `.` segments leaves whole ones, so every valid path is a valid reference.
	let rel = Relative::new(base.as_str()).unwrap_or_else(|err| panic!("{base:?} is no reference: {err}"));
	if let Some(resolved) = target.try_resolve(&rel) {
		assert_eq!(Ok(resolved), target.resolve(&rel), "try_resolve disagreed with resolve");
	}

	// The moq-transport namespace tuple is the same path back, so the mapping is symmetric.
	let mut tuple = Vec::new();
	let form = Form::LeadingOnes;
	if ietf::namespace::encode_namespace(&mut Encoder::new(&mut tuple, form), &target).is_ok() {
		let decoded = ietf::namespace::decode_namespace(&mut Decoder::new(&tuple, form))
			.expect("could not decode our own namespace");
		assert_eq!(decoded, target, "path did not survive the namespace tuple");
	}

	// The wire form is the same path back, whenever the path is expressible at all.
	let version = lite::Version::Lite05;
	if let Ok(encoded) = target.encode_bytes(version) {
		let (decoded, used) = Path::decode_slice(&encoded, version).expect("could not decode our own encoding");
		assert_eq!(
			used,
			encoded.len(),
			"our own encoding left {} bytes",
			encoded.len() - used
		);
		assert_eq!(decoded, target, "path did not survive a round trip");
	}

	true
}

/// A generated fuzzer input.
pub struct Seed {
	/// The target whose corpus it belongs in.
	pub target: &'static str,
	/// The dispatch arm it aims at. Only the tests use this, to check that no arm is
	/// left with nothing that reaches it.
	pub kind: u8,
	/// The bytes to feed the target.
	pub data: Vec<u8>,
}

/// Lite seeds whose envelope bytes the uniform sweep never forms, on the newest
/// version: a typed empty TRACKS_SYNCED, an AUTH_OK reply, every route message, and
/// an ANNOUNCE_REQUEST and its ANNOUNCE_OK (the sweep sets ROUTE's type byte but
/// fills its size byte with the body pattern, so none decodes whole), and a DATAGRAMS
/// request, whose seven fields outgrow the sweep's longest body.
const TYPED_LITE_SEEDS: &[(u8, &[u8])] = &[
	(22, &[4, 0]),
	(29, &[7, 0, 0, 0, 0, 0, 0, 0]),
	(26, &[0, 3, 0, 0, 0]),
	// ROUTE, ROUTE_END, DEAD, DRAIN, ANNOUNCE_FLOOR, ANNOUNCE_REQUEST, ANNOUNCE_OK.
	(5, &[7, 7, 1, 7, 0, 0, 0, 0x80, 1]),
	(5, &[8, 1, 0]),
	(5, &[9, 5, 7, 0, 2, 9, 0]),
	(5, &[10, 2, 7, 0]),
	(5, &[3, 2, 0, 1]),
	(5, &[5, 4, 0, 1, 0, 0]),
	(5, &[6, 0]),
];

/// The inputs the fuzzer starts from: every (version, type) pair the dispatch knows,
/// bodied with byte patterns that decode as small valid fields.
///
/// Generated rather than committed so the corpus follows the dispatch instead of
/// rotting next to it. `just rs fuzz` writes these out before each run; the tests
/// below replay them.
pub fn seeds() -> Vec<Seed> {
	// Each is a small valid varint (and an empty or short string): 0x10 additionally
	// opens the IETF group header's flag range, and 0x02 its FETCH_TYPE range, neither
	// of which the others reach.
	const FILLS: &[u8] = &[0x00, 0x01, 0x02, 0x10];
	const LENGTHS: std::ops::RangeInclusive<u8> = 0..=6;

	let mut seeds = Vec::new();

	// Two body framings per type, because only the control messages carry a size
	// prefix: the stream headers, datagrams, and parameter maps are read raw.
	for version in 0..LITE_VERSIONS.len() as u8 {
		for kind in 0..LITE_KINDS {
			for fill in FILLS {
				for len in LENGTHS {
					let body = std::iter::repeat_n(*fill, len as usize);

					// A one-byte varint size prefix covers anything this small.
					let mut prefixed = vec![version, kind, len];
					prefixed.extend(body.clone());
					seeds.push(Seed {
						target: "lite",
						kind,
						data: prefixed,
					});

					let mut raw = vec![version, kind];
					raw.extend(body);
					seeds.push(Seed {
						target: "lite",
						kind,
						data: raw,
					});
				}
			}
		}
	}

	for &(kind, body) in TYPED_LITE_SEEDS {
		let mut data = vec![(LITE_VERSIONS.len() - 1) as u8, kind];
		data.extend_from_slice(body);
		seeds.push(Seed {
			target: "lite",
			kind,
			data,
		});
	}

	for (selector, version) in ietf_versions() {
		for kind in 0..IETF_KINDS {
			for fill in FILLS {
				for len in LENGTHS {
					let body = std::iter::repeat_n(*fill, len as usize);

					let mut prefixed = vec![selector, kind];
					ietf_seed_length(&mut prefixed, version, u64::from(len));
					prefixed.extend(body.clone());
					seeds.push(Seed {
						target: "ietf",
						kind,
						data: prefixed,
					});

					let mut raw = vec![selector, kind];
					raw.extend(body);
					seeds.push(Seed {
						target: "ietf",
						kind,
						data: raw,
					});
				}
			}
		}
	}

	// SETUP has its own type prefix, which uniform bodies cannot synthesize.
	for (selector, version) in ietf_versions() {
		let outer = crate::Version::ietf(version);
		let parameters = ietf::Parameters::default().encode_bytes(version).unwrap();
		let mut data = vec![selector, IETF_SETUP_KIND];
		data.extend(crate::setup::Setup { parameters }.encode_bytes(outer).unwrap());
		seeds.push(Seed {
			target: "ietf",
			kind: IETF_SETUP_KIND,
			data,
		});
	}

	// The `moql` SETUP pair, framed as lite-01/02, also has its own type prefix.
	for (index, version) in LITE_VERSIONS.iter().enumerate() {
		let outer = crate::Version::lite(*version);
		let client = crate::setup::Client {
			versions: coding::Versions::from([outer.into()]),
			parameters: Default::default(),
		};
		let server = crate::setup::Server {
			version: outer.into(),
			parameters: Default::default(),
		};
		let (Ok(client), Ok(server)) = (client.encode_bytes(outer), server.encode_bytes(outer)) else {
			continue;
		};
		for (kind, message) in [(27, client), (28, server)] {
			let mut data = vec![index as u8, kind];
			data.extend(message);
			seeds.push(Seed {
				target: "lite",
				kind,
				data,
			});
		}
	}

	// FETCH is the one arm the sweep above cannot reach: its body ends in a parameter
	// count, and a uniform fill never lands a zero there. Build it from the encoder
	// instead, which also means a field change breaks the build rather than the seed.
	// Draft-22 dropped the joining forms, so each draft gets whichever layout it has.
	for (selector, version) in ietf_versions() {
		let fetch_types = [
			ietf::FetchType::AbsoluteJoining {
				subscriber_request_id: ietf::RequestId(0),
				group_id: 0,
			},
			ietf::FetchType::Filtered {
				namespace: crate::Path::from_static("a"),
				track: "b".into(),
				filter: ietf::Filter::Relative(1),
			},
		];
		let Some(encoded) = fetch_types.into_iter().find_map(|fetch_type| {
			let fetch = ietf::Fetch {
				authorization_token: None,
				request_id: ietf::RequestId(0),
				subscriber_priority: 128,
				group_order: ietf::GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			};
			fetch.encode_bytes(version).ok()
		}) else {
			continue;
		};

		let mut data = vec![selector, 1];
		data.extend_from_slice(&encoded);
		seeds.push(Seed {
			target: "ietf",
			kind: 1,
			data,
		});
	}

	// A SUBSCRIBE_OK carrying LARGEST_OBJECT, whose value is two bare varints. A uniform
	// fill never lands a valid parameter count followed by a Location, so build it from
	// the encoder.
	for (selector, version) in ietf_versions() {
		let subscribe_ok = ietf::SubscribeOk {
			track_alias: 0,
			largest: Some(ietf::Location { group: 427, object: 0 }),
			properties: Default::default(),
		};

		let Ok(encoded) = subscribe_ok.encode_bytes(version) else {
			continue;
		};

		let mut data = vec![selector, 12];
		data.extend_from_slice(&encoded);
		seeds.push(Seed {
			target: "ietf",
			kind: 12,
			data,
		});
	}

	// Announce streams from our own encoder: routes sharing path heads and relay tails,
	// with retractions and updates moving the bases around.
	let mut announced = Vec::new();
	for n in 0..12u64 {
		let suffix = Path::new(&format!("pid{}/private/channel_{}/health-{n}", n % 3, n % 2)).unwrap();
		announced.push(Announced::Start(suffix, vec![100 + n % 3, 1 << 40, 1 << 41]));
		if n % 4 == 3 {
			announced.push(Announced::Update(n, vec![200, 1 << 41]));
		}
		if n % 5 == 4 {
			announced.push(Announced::End(n));
		}
		seeds.push(Seed {
			target: "announce",
			kind: 0,
			data: encode_announces(&announced, true),
		});
	}

	// One of each length tag in both codecs, plus the all-ones forms that only the
	// leading-ones codec accepts.
	for selector in 0..12u8 {
		for fill in [0x00u8, 0x01, 0x40, 0x80, 0xC0, 0xFE, 0xFF] {
			for len in 1..=9u8 {
				let mut data = vec![selector];
				data.extend(std::iter::repeat_n(fill, len as usize));
				seeds.push(Seed {
					target: "varint",
					kind: 0,
					data,
				});
			}
		}
	}

	for text in [
		"",
		"/",
		"//",
		"a",
		"a/b",
		"a/b/c",
		"a//b",
		"/a/b/",
		".",
		"..",
		"a/.",
		"a/..",
		"./a",
		"../a",
		"a\nb",
		"a/b\na/b",
		"a/b/c\na/b",
		"a/c\na/b",
		"c\na/b",
		"a\na/b",
		"a/..\na/b",
		"a/b\n",
		"\na/b",
		"a/b\n..",
		"a/b\n../..",
		"a/b/c\n.",
		"a/b\na/b/c",
	] {
		seeds.push(Seed {
			target: "path",
			kind: 0,
			data: text.as_bytes().to_vec(),
		});
	}

	// Length prefixes at and one past each cap, ahead of a body far too short for them, so
	// the fuzzer starts beside every rejection path instead of searching for its bound: a
	// moq-lite message's size (0xffff for most, a segment for ANNOUNCE_INIT) and a
	// moq-transport control message's length field.
	for (index, version) in LITE_VERSIONS.iter().enumerate() {
		for kind in 0..LITE_KINDS {
			let announce_init = <crate::lite::AnnounceInit as crate::lite::Message>::MAX_SIZE as u64;
			for size in limits(&[0xffff, announce_init]) {
				let mut data = vec![index as u8, kind];
				Encoder::new(&mut data, (*version).into()).varint(size).unwrap();
				data.extend_from_slice(&[0; 4]);
				seeds.push(Seed {
					target: "lite",
					kind,
					data,
				});
			}
		}
	}
	for (selector, version) in ietf_versions() {
		for kind in 0..IETF_KINDS {
			let mut prefix = vec![selector, kind];
			let cap = if kind == IETF_SETUP_KIND {
				Encoder::new(&mut prefix, version.into())
					.varint(crate::setup::SETUP)
					.unwrap();
				crate::setup::MAX_SETUP_SIZE as u64
			} else {
				ietf::message::MAX_CONTROL_MESSAGE_SIZE as u64
			};
			// Only a varint can declare a length past the cap.
			let lengths = [cap, cap + 1];
			let lengths = &lengths[..if version.varint_length() { 2 } else { 1 }];
			for &length in lengths {
				let mut data = prefix.clone();
				ietf_seed_length(&mut data, version, length);
				data.extend_from_slice(&[0; 4]);
				seeds.push(Seed {
					target: "ietf",
					kind,
					data,
				});
			}
		}
	}

	seeds.extend(ingest::seeds());
	seeds.extend(ingest::limit_seeds());
	seeds.extend(request::seeds());
	seeds.extend(session::seeds());

	seeds
}

/// Write a length without a body, so a seed can deliberately declare too much.
fn ietf_seed_length(data: &mut Vec<u8>, version: ietf::Version, length: u64) {
	if version.varint_length() {
		Encoder::new(data, version.into()).varint(length).unwrap();
	} else {
		data.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
	}
}

/// Each of `caps`, and one past it.
pub(crate) fn limits(caps: &[u64]) -> impl Iterator<Item = u64> + '_ {
	caps.iter().flat_map(|cap| [*cap, cap + 1])
}

type FrameReader = coding::Reader<crate::transport::poll::Buffered<Chunks>, lite::Version>;

/// Frames arriving on concurrent group streams, as the frame bench times them: one
/// frame per stream, read a chunk per stream per poll turn so the streams interleave
/// the way a session's do.
///
/// `budget` is what the session may allocate up front, so `Some(usize::MAX)` allocates
/// every declared size when the first byte lands and `Some(0)` grows every buffer with
/// the bytes received.
pub struct FrameRecv {
	streams: Vec<Option<Stream>>,
	chunk: usize,
	// Keeps the groups' track alive.
	_track: track::Producer,
	_broadcast: broadcast::Producer,
}

struct Stream {
	reader: FrameReader,
	frame: frame::Producer,
	readers: Vec<FrameRead>,
}

/// A subscriber reading a stream's frame while it arrives, as a relay forwards it.
///
/// It keeps every chunk until the run ends, as a send queue would, so the chunks it read
/// before the frame's buffer grew still hold the buffer they were cut from.
struct FrameRead {
	group: group::Consumer,
	frame: Option<frame::Consumer>,
	held: Vec<Bytes>,
}

impl FrameRead {
	/// Read every chunk published so far, returning how many.
	fn read(&mut self, waiter: &kio::Waiter) -> usize {
		let frame = match &mut self.frame {
			Some(frame) => frame,
			None => match self.group.poll_next_frame(waiter) {
				std::task::Poll::Ready(res) => self.frame.insert(res.unwrap().expect("the frame is in flight")),
				std::task::Poll::Pending => return 0,
			},
		};
		let mut reads = 0;
		while let std::task::Poll::Ready(chunk) = frame.poll_read_chunk(waiter) {
			let Some(chunk) = chunk.unwrap() else { break };
			self.held.push(chunk);
			reads += 1;
		}
		reads
	}
}

impl FrameRecv {
	/// `streams` frames of `size` bytes, delivered `chunk` bytes at a time.
	/// `None` gives the session's default budget.
	pub fn new(streams: usize, size: usize, chunk: usize, budget: Option<usize>) -> Self {
		// Unbounded, so eviction never aborts a group mid-frame.
		let mut info = broadcast::Info::new();
		info.pool = cache::Pool::unbounded();
		info.frames = budget.map(frame::Budget::new).unwrap_or_default();
		let broadcast = info.produce();
		let track = broadcast
			.create_track(
				"frames",
				crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
			)
			.unwrap();
		let payload = bytes::Bytes::from(vec![0u8; size]);

		let streams = (0..streams)
			.map(|_| {
				let group = track.append_next().unwrap();
				// Each group starts at its own key, so the starts increase.
				let info = frame::Info {
					size: size as u64,
					timestamp: crate::Timestamp::from_millis(group.start).unwrap(),
				};
				let frame = group.create_frame(info).unwrap();
				let stream = Chunks {
					payload: payload.clone(),
					chunk,
					ready: true,
				};
				Some(Stream {
					reader: coding::Reader::new(crate::transport::poll::Buffered::new(stream), lite::Version::Lite05),
					frame,
					readers: Vec::new(),
				})
			})
			.collect();

		Self {
			streams,
			chunk,
			_track: track,
			_broadcast: broadcast,
		}
	}

	/// Add `readers` subscribers to each stream, reading its frame after every chunk it
	/// receives.
	pub fn with_readers(mut self, readers: usize) -> Self {
		for stream in self.streams.iter_mut().flatten() {
			let size = stream.frame.size as usize;
			// A read ends at the bytes published or its segment's end, whichever is first.
			let reads = size.div_ceil(self.chunk) + size.div_ceil(frame::SEGMENT);
			stream.readers = (0..readers)
				.map(|_| FrameRead {
					group: stream.frame.group().consume(),
					frame: None,
					held: Vec::with_capacity(reads),
				})
				.collect();
		}
		self
	}

	/// Receive every frame, round-robin a chunk at a time, then drop them. Returns the
	/// chunks the readers read.
	pub fn run(mut self) -> usize {
		let waiter = &kio::Waiter::noop();
		let mut open = self.streams.len();
		let mut reads = 0;
		while open > 0 {
			for slot in &mut self.streams {
				let Some(stream) = slot else { continue };
				let received = stream.reader.poll_read_frame(waiter, &mut stream.frame);
				for reader in &mut stream.readers {
					reads += reader.read(waiter);
				}
				if let std::task::Poll::Ready(res) = received {
					res.unwrap();
					let stream = slot.take().unwrap();
					let group = stream.frame.finish().unwrap();
					group.finish().unwrap();
					open -= 1;
				}
			}
		}
		reads
	}
}

/// A stream that hands over one chunk of its payload, then blocks until polled again.
struct Chunks {
	payload: bytes::Bytes,
	chunk: usize,
	ready: bool,
}

impl crate::transport::poll::Chunks for Chunks {
	type Error = NoError;

	// Zero-copy, like the QUIC stacks, so only the frame buffer's own copy is timed.
	fn poll_read_chunk(
		&mut self,
		_waiter: &kio::Waiter,
		max: usize,
	) -> std::task::Poll<Result<Option<bytes::Bytes>, NoError>> {
		self.ready = !self.ready;
		if self.ready {
			return std::task::Poll::Pending;
		}
		if self.payload.is_empty() {
			return std::task::Poll::Ready(Ok(None));
		}
		let n = self.chunk.min(max).min(self.payload.len());
		std::task::Poll::Ready(Ok(Some(self.payload.split_to(n))))
	}

	fn stop(&mut self, _code: u32) {}
}

/// [`Chunks`] never fails.
#[derive(Debug)]
struct NoError;

impl std::fmt::Display for NoError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("no error")
	}
}

impl std::error::Error for NoError {}

impl crate::transport::Error for NoError {
	fn session_error(&self) -> Option<(u32, String)> {
		None
	}
}

/// One group's stream on a receiving session, as the backing bench feeds it: each frame's
/// payload arrives as the chunks given, exactly as a transport hands them over, and passes
/// through the session's frame reader into the cache.
///
/// A chunk keeps whatever allocation it was sliced from, so the bench can see which
/// receive buffers the cached frames keep alive.
pub struct GroupRecv {
	reader: coding::Reader<crate::transport::poll::Buffered<Queue>, lite::Version>,
	queue: std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Bytes>>>,
	group: Option<group::Producer>,
}

impl GroupRecv {
	/// Receive frames into `group`.
	pub fn new(group: group::Producer) -> Self {
		let queue = std::rc::Rc::default();
		let stream = Queue(std::rc::Rc::clone(&queue));
		Self {
			reader: coding::Reader::new(crate::transport::poll::Buffered::new(stream), lite::Version::Lite05),
			queue,
			group: Some(group),
		}
	}

	/// Receive one frame whose payload is `chunks`, in order, and commit it.
	pub fn frame(&mut self, timestamp: crate::Timestamp, chunks: impl IntoIterator<Item = Bytes>) -> crate::Result<()> {
		let mut size = 0;
		self.queue
			.borrow_mut()
			.extend(chunks.into_iter().inspect(|chunk| size += chunk.len()));
		let group = self.group.take().ok_or(crate::Error::Closed)?;
		let mut frame = group.create_frame(frame::Info {
			size: size as u64,
			timestamp,
		})?;
		match self.reader.poll_read_frame(&kio::Waiter::noop(), &mut frame) {
			std::task::Poll::Ready(Ok(())) => {}
			std::task::Poll::Ready(Err(err)) => return Err(err),
			std::task::Poll::Pending => unreachable!("every chunk of the frame is queued"),
		}
		self.group = Some(frame.finish()?);
		Ok(())
	}

	/// Finish the group, which stays cached until dropped or aborted.
	pub fn finish(mut self) -> crate::Result<group::Finished> {
		self.group.take().ok_or(crate::Error::Closed)?.finish()
	}
}

/// The chunks queued by [`GroupRecv::frame`], handed over one at a time without copying.
struct Queue(std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Bytes>>>);

impl crate::transport::poll::Chunks for Queue {
	type Error = NoError;

	fn poll_read_chunk(
		&mut self,
		_waiter: &kio::Waiter,
		max: usize,
	) -> std::task::Poll<Result<Option<bytes::Bytes>, NoError>> {
		let mut queue = self.0.borrow_mut();
		let Some(front) = queue.front_mut() else {
			return std::task::Poll::Pending;
		};
		let chunk = match front.len() > max {
			true => front.split_to(max),
			false => queue.pop_front().expect("front exists"),
		};
		std::task::Poll::Ready(Ok(Some(chunk)))
	}

	fn stop(&mut self, _code: u32) {}
}

/// A source-selection watch for the private request-lifetime benchmark.
pub struct RequestValidity {
	watch: crate::model::broadcast::RequestValidity,
	/// Every period [`Self::start`] captured. A pending request holds its route and
	/// answering leases until it ends, so a replacement closes both without freeing
	/// either, and the benchmark must not charge it for freeing them.
	periods: Vec<crate::model::broadcast::RequestValidity>,
}

impl RequestValidity {
	/// Watch which identity this route's peer selects for a path.
	pub fn new(route: &crate::origin::Claim, path: &crate::Path) -> Self {
		Self {
			watch: crate::model::broadcast::RequestValidity::for_source(route, path),
			periods: Vec::new(),
		}
	}

	/// Capture the lifetime of one pending request, retaining its leases until this drops.
	pub fn start(&mut self) -> kio::Consumer<()> {
		let period = self.watch.start();
		let crate::model::broadcast::RequestValidity::Period(route, ..) = &period else {
			unreachable!("a source watch always captures a route lease");
		};
		let route = route.clone();
		self.periods.push(period);
		route
	}
}

/// Kani proofs of the fuzz bodies over every input up to a bound (`just rs kani`): what
/// the fuzzer samples, proved for every input. Each harness states its unwind bound.
#[cfg(kani)]
mod proofs {
	/// The `varint` target, for every selector and every byte string up to the longest
	/// encoding: it never panics, and its round-trip assertions hold.
	#[kani::proof]
	#[kani::unwind(11)]
	fn varint_target() {
		let bytes: [u8; 1 + crate::coding::varint::MAX_LEN] = kani::any();
		let len: usize = kani::any_where(|&len| len <= bytes.len());
		super::varint(&bytes[..len]);
	}
}

#[cfg(test)]
mod tests;
