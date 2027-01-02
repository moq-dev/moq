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

mod announce;
mod corpus;
mod ingest;
mod mesh;
mod messages;
mod origin;
mod receive;
mod request;
mod route;
mod sample;
mod seeds;
mod session;
mod tracks;
mod wire;

pub use corpus::record;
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

pub use announce::{
	AnnounceWriter, Announced, Snapshot, announce, announce_stream, decode_announces, decode_namespaces,
	encode_announces, encode_namespaces, excluding, minted_identity, received, replay, requests_route, route_hops,
	route_info, route_update, snapshot, start_at, update_route,
};
pub use messages::{
	Messages, RequestValidity, decode_path, decode_subscribe, decode_varints, encode_path, encode_subscribe,
	encode_varints,
};
pub use origin::{
	Feeds, Interests, Meter, ProbeTarget, Sharer, bump_publisher_bytes, feeds, interests, path_meter, session_meter,
	track_meter, watch,
};
pub use receive::{FrameRecv, GroupRecv};
pub use route::{RouteAsker, RouteFollower, RouteNode, RouteRelay};
pub use sample::LiteSample;
pub use seeds::{Seed, seeds};
pub use tracks::{
	CanonicalStorage, DropSet, EmptyJoin, FrameBatch, LiveEdges, MissProbe, ObjectBatch, RankedDrain, Rivals, Standbys,
	Verdicts, last_timed_id, object_group,
};
pub use wire::{ietf_wire, lite_wire, path, varint};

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
	// scan:allow(error-branch, test): fuzz oracle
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
		min_rtt: None,
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		reach: true,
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
		min_rtt: None,
		hops: None,
		item: crate::route::node::Attr::new(epoch),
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

fn varint_version(selector: u8) -> crate::Version {
	match selector % 2 {
		0 => LITE_VERSIONS[(selector as usize / 2) % LITE_VERSIONS.len()].into(),
		_ => ietf_version(selector / 2).into(),
	}
}

/// The moq-transport draft the [`Messages`] mix is encoded at: a leading-ones varint draft.
const BENCH_IETF: ietf::Version = ietf::Version::Draft22;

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

/// Each of `caps`, and one past it.
pub(crate) fn limits(caps: &[u64]) -> impl Iterator<Item = u64> + '_ {
	caps.iter().flat_map(|cap| [*cap, cap + 1])
}

type FrameReader = coding::Reader<crate::transport::poll::Buffered<Chunks>, lite::Version>;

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
