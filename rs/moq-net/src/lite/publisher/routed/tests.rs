//! The lite-07 answer checked over random grant changes, claims, mounts, and edits,
//! interleaved with the order its node keys' output is sent in.
//!
//! Two promises, each judged as a peer sees the stream:
//!
//! - When a prefix's SYNCED goes out, every claim the grant in effect shows under it has had
//!   its Start. The grant in effect is the one whose change the session's key answered last;
//!   a change queued behind it may only take claims away. A claim is owed only when it was
//!   there before the read that tells it started: the edit adding the prefix, or the grant
//!   change in effect. What a fresh answer under that grant tells for the prefix is what the
//!   grant shows.
//! - A claim that leaves while its publisher still announces it ends as lost, never as
//!   withdrawn.
//! - A claim is shown only where its publisher's grant covers every path beneath it, so a
//!   request there never fails Unroutable for want of a route.
//!
//! `MOQ_ANSWER_SEED` and `MOQ_ANSWER_CASES` pick the cases.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestRunner};

use super::Answer;
use crate::coding::Decode;
use crate::lite::{self, AnnounceBroadcast, Version, subscriber::route_stream::Writer, test_transport::*};
use crate::model::ProduceTest;
use crate::{Hop, Identity, Path, Prefix, Prefixes, origin};

/// Where claims are announced: some above what grants and prefixes name, some deeper than a
/// grant reaches, one hidden, and some beneath the mount target `s`.
const PATHS: &[&str] = &["a", "a/x", "a/x/y", "a/.h", "a/m/x", "b", "b/c", "b/c/d", "s", "s/x"];

/// The scopes claims are announced through, which bound what each may serve.
const SCOPES: &[&[&str]] = &[&[""], &["a/x", "b/x"]];

/// The grants the peer gives: widen, narrow, move, and revoke between them.
const GRANTS: &[&[&str]] = &[
	&[""],
	&["a"],
	&["b"],
	&["a/x"],
	&["a/x/y"],
	&["a/m"],
	&["a", "b"],
	&["a", "b/c"],
	&[],
];

/// The prefixes the peer asks for.
const PREFIXES: &[&str] = &["", "a", "a/x", "b", "a/m", "s"];

/// The handle's mount, if any: its point and target.
const MOUNTS: &[Option<(&str, &str)>] = &[None, Some(("a", "s")), Some(("a/m", "s"))];

/// The handle's own scope.
const HANDLES: &[&[&str]] = &[&[""], &["a", "b", "s"]];

fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

fn prefixes(members: &[&str]) -> Prefixes {
	members
		.iter()
		.map(|member| Prefix::try_from(*member).unwrap())
		.collect()
}

fn grant(index: usize) -> crate::auth::Grant {
	{
		let mut grant = crate::auth::Grant::default();
		grant.publish = Prefixes::new();
		grant.subscribe = prefixes(GRANTS[index]);
		grant.expires = None;
		grant
	}
}

#[derive(Clone, Debug)]
enum Op {
	/// The grant changes and the session notices.
	Grant(usize),
	/// The grant changes, noticed only by the peer's next edit.
	Quiet(usize),
	Announce {
		path: usize,
		scope: usize,
	},
	Withdraw(usize),
	Reprice {
		path: usize,
		cost: u64,
	},
	/// Removes the prefixes in effect whose bit is set, and adds these.
	Edit {
		remove: u8,
		add: Vec<(usize, bool)>,
	},
	/// Send one thing the session's key queued.
	Main,
	/// Send everything the session's key queued.
	Drain,
	/// Send one thing a mount queued.
	Mount(usize),
}

#[derive(Clone, Debug)]
struct Case {
	mount: usize,
	handle: usize,
	initial: Option<usize>,
	/// Claims announced before anything else, each a path and a scope.
	claims: Vec<(usize, usize)>,
	ops: Vec<Op>,
	/// Whether what is left goes out the mounts' first, rather than the session's key's
	/// first as a session sends it.
	mounts_first: bool,
}

/// A prefix to ask for, the root most often: it holds every region a grant moves between.
fn prefix() -> impl Strategy<Value = usize> {
	prop_oneof![2 => Just(0), 3 => 1..PREFIXES.len()]
}

fn op() -> impl Strategy<Value = Op> {
	prop_oneof![
		6 => (0..GRANTS.len()).prop_map(Op::Grant),
		1 => (0..GRANTS.len()).prop_map(Op::Quiet),
		2 => (0..PATHS.len(), 0..SCOPES.len()).prop_map(|(path, scope)| Op::Announce { path, scope }),
		1 => (0..PATHS.len()).prop_map(Op::Withdraw),
		4 => (0..PATHS.len(), 1..4u64).prop_map(|(path, cost)| Op::Reprice { path, cost }),
		3 => (any::<u8>(), proptest::collection::vec((prefix(), any::<bool>()), 0..3))
			.prop_map(|(remove, add)| Op::Edit { remove, add }),
		5 => Just(Op::Main),
		2 => Just(Op::Drain),
		3 => (0..4usize).prop_map(Op::Mount),
	]
}

fn case() -> impl Strategy<Value = Case> {
	(
		prop_oneof![1 => Just(0), 4 => 1..MOUNTS.len()],
		0..HANDLES.len(),
		proptest::option::weighted(0.8, 0..GRANTS.len()),
		proptest::collection::vec((0..PATHS.len(), 0..SCOPES.len()), 0..6),
		proptest::collection::vec(op(), 1..24),
		any::<bool>(),
	)
		.prop_map(|(mount, handle, initial, claims, ops, mounts_first)| Case {
			mount,
			handle,
			initial,
			claims,
			ops,
			mounts_first,
		})
}

/// A claim as the peer holds it: its path from the session's root, and its identity.
type Held = (Path, Identity);

/// The announce stream's bytes, decoded as the peer reads them.
struct Peer {
	writes: Arc<Mutex<Vec<u8>>>,
	cursor: usize,
	decoder: lite::AnnounceDecoder,
	/// The claims it holds, by Announce ID.
	live: BTreeMap<u64, Held>,
}

impl Peer {
	fn new(log: &Log) -> Self {
		Self {
			writes: log.writes.clone(),
			cursor: 0,
			decoder: lite::AnnounceDecoder::default(),
			live: BTreeMap::new(),
		}
	}

	/// Every message written since the last call.
	fn take(&mut self) -> Vec<AnnounceBroadcast> {
		let buf = self.writes.lock().unwrap()[self.cursor..].to_vec();
		let mut slice = &buf[..];
		let mut msgs = Vec::new();
		while !slice.is_empty() {
			let msg = crate::coding::decode_buf(&mut slice, Version::Lite07, |r, v| AnnounceBroadcast::decode(r, v));
			msgs.push(msg.expect("announce message"));
		}
		self.cursor += buf.len();
		msgs
	}

	fn start(&mut self, suffix: &lite::PathRef, identity: &Identity) -> Held {
		let path = self
			.decoder
			.start(Some(suffix.clone()))
			.unwrap()
			.expect("a path the peer holds");
		let held = (path, identity.clone());
		self.live.insert(self.decoder.last(), held.clone());
		held
	}

	fn end(&mut self, id: u64) -> Held {
		self.decoder.end(id).unwrap();
		self.live.remove(&id).expect("ends a live claim")
	}

	/// Both ends drop every claim within a prefix the edit removed.
	fn drop_within(&mut self, removed: &[Path]) {
		let gone: Vec<u64> = (self.live.iter())
			.filter(|(_, (path, _))| removed.iter().any(|prefix| path.has_prefix(prefix)))
			.map(|(id, _)| *id)
			.collect();
		for id in gone {
			self.end(id);
		}
	}

	fn holds(&self) -> BTreeSet<Held> {
		self.live.values().cloned().collect()
	}
}

/// A writer to a fresh log, and the peer reading it.
fn stream() -> (Writer, Peer) {
	let log = Log::default();
	let peer = Peer::new(&log);
	let writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	(writer, peer)
}

fn flush(writer: &mut Writer) {
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
}

/// What a fresh answer on `consumer` under `grant` reads and tells for `prefix`, once it settles.
struct View {
	reads: BTreeSet<Path>,
	shown: BTreeSet<Held>,
}

/// What a fresh answer on `consumer` under `grant` reads and tells for `prefix`, once it settles.
fn shown(consumer: &origin::Consumer, grant: Option<usize>, prefix: &Path, hidden: bool) -> View {
	let auth = crate::auth::Link::new(false);
	if let Some(index) = grant {
		auth.handle().authorize(&self::grant(index));
	}
	let mut answer = Answer::alone_on(consumer.clone(), auth);
	let (mut writer, mut peer) = stream();
	answer
		.request(false, Vec::new(), vec![(prefix.clone(), hidden)])
		.unwrap();
	answer.drain(&mut writer).unwrap();
	// What it settles to, judged again from scratch, so its own SYNCED proves nothing.
	answer.resync(&mut writer).unwrap();
	flush(&mut writer);
	for msg in peer.take() {
		match msg {
			AnnounceBroadcast::Start { suffix, identity, .. } => {
				peer.start(&suffix, &identity);
			}
			AnnounceBroadcast::End { id, .. } => {
				peer.end(id);
			}
			_ => {}
		}
	}
	let reads = (answer.prefixes.values().next())
		.map(|prefix| prefix.reads.clone())
		.unwrap_or_default();
	View {
		reads,
		shown: peer.holds(),
	}
}

/// A prefix in effect: its path, its Hidden, and the step that asked for it.
struct Asked {
	path: Path,
	hidden: bool,
	at: usize,
}

/// An edit not answered yet: the Prefix IDs it removes, the prefixes it adds, and its step.
struct Edit {
	remove: Vec<u64>,
	add: Vec<(u64, Path, bool)>,
	at: usize,
}

/// A claim the origin holds: its route, identity, the scope it was announced through, and
/// the step that announced it.
struct Claimed {
	route: crate::model::AnnounceProducer,
	identity: Identity,
	scope: usize,
	at: usize,
}

struct Sim {
	origin: origin::Producer,
	/// The handle's mount: its point and target.
	mount: Option<(Path, Path)>,
	consumer: origin::Consumer,
	auth: crate::auth::Link,
	answer: Answer,
	writer: Writer,
	peer: Peer,
	/// The step of each op that is no drain, so a claim's age compares with a read's.
	step: usize,
	claims: BTreeMap<usize, Claimed>,
	next_identity: u64,
	/// The grant the answer started from, then each change it queued, with its step.
	grants: Vec<(usize, Option<usize>)>,
	/// The grant last given, queued or not.
	given: Option<usize>,
	prefixes: BTreeMap<u64, Asked>,
	next_prefix: u64,
	edit: Option<Edit>,
	/// The prefixes in effect whose SYNCED went out.
	synced: BTreeSet<u64>,
}

impl Sim {
	fn new(case: &Case) -> Self {
		let origin = Hop::new(1).unwrap().produce();
		let handle = prefixes(HANDLES[case.handle]);
		let consumer = match MOUNTS[case.mount] {
			Some((at, target)) => origin.mount(at, target).unwrap().scope("", &handle).unwrap().consume(),
			None => origin.consume().scope("", &handle).unwrap(),
		};
		let auth = crate::auth::Link::new(false);
		if let Some(index) = case.initial {
			auth.handle().authorize(&grant(index));
		}
		let answer = Answer::alone_on(consumer.clone(), auth.clone());
		let (writer, peer) = stream();
		Self {
			origin,
			mount: MOUNTS[case.mount].map(|(at, target)| (path(at), path(target))),
			consumer,
			auth,
			answer,
			writer,
			peer,
			step: 0,
			claims: BTreeMap::new(),
			next_identity: 0,
			grants: vec![(0, case.initial)],
			given: case.initial,
			prefixes: BTreeMap::new(),
			next_prefix: 0,
			edit: None,
			synced: BTreeSet::new(),
		}
	}

	/// How many grant changes the session's key queued and has not answered.
	fn unanswered(&self) -> usize {
		(self.answer.markers.iter())
			.filter(|marker| matches!(marker, super::Marker::Grant { .. }))
			.count()
	}

	/// Run `f`, recording a grant change it queued.
	fn queues<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
		let before = self.unanswered();
		let out = f(self);
		if self.unanswered() > before {
			self.grants.push((self.step, self.given));
		}
		out
	}

	fn apply(&mut self, op: &Op) -> Result<(), TestCaseError> {
		if !matches!(op, Op::Main | Op::Drain | Op::Mount(_)) {
			self.step += 1;
		}
		match op {
			Op::Grant(index) | Op::Quiet(index) => {
				self.given = Some(*index);
				self.auth.handle().authorize(&grant(*index));
				if matches!(op, Op::Grant(_)) {
					self.queues(|sim| sim.answer.poll_permit(&kio::Waiter::noop()))
						.map_err(|err| TestCaseError::fail(format!("poll_permit: {err:?}")))?;
				}
			}
			Op::Announce { path: index, scope } => {
				if self.claims.contains_key(index) {
					return Ok(());
				}
				let Ok(producer) = self.origin.scope("", &prefixes(SCOPES[*scope])) else {
					return Ok(());
				};
				self.next_identity += 1;
				let identity: Identity = format!("i{}", self.next_identity).parse().unwrap();
				let info = origin::RouteInfo::new().with_identity(identity.clone(), 0);
				if let Ok(route) = producer.announce(PATHS[*index], info) {
					let at = self.step;
					let scope = *scope;
					self.claims.insert(
						*index,
						Claimed {
							route,
							identity,
							scope,
							at,
						},
					);
				}
			}
			Op::Withdraw(index) => {
				self.claims.remove(index);
			}
			Op::Reprice { path: index, cost } => {
				if let Some(held) = self.claims.get(index) {
					let info = origin::RouteInfo::new()
						.with_identity(held.identity.clone(), 0)
						.with_cost(*cost);
					held.route.update(info).unwrap();
				}
			}
			Op::Edit { remove, add } => {
				if self.edit.is_some() {
					return Ok(());
				}
				let remove: Vec<u64> = (self.prefixes.keys().enumerate())
					.filter(|(bit, _)| *bit < 8 && remove & (1 << bit) != 0)
					.map(|(_, id)| *id)
					.collect();
				// Only what a peer may ask for: no prefix twice, or at or below another in the set.
				let mut set: Vec<Path> = (self.prefixes.iter())
					.filter(|(id, _)| !remove.contains(id))
					.map(|(_, asked)| asked.path.clone())
					.collect();
				let mut adds = Vec::new();
				for (index, hidden) in add {
					let prefix = path(PREFIXES[*index]);
					if set
						.iter()
						.all(|other| !other.has_prefix(&prefix) && !prefix.has_prefix(other))
					{
						set.push(prefix.clone());
						adds.push((prefix, *hidden));
					}
				}
				let add = adds;
				let asked = self.queues(|sim| sim.answer.request(false, remove.clone(), add.clone()));
				prop_assert!(asked.is_ok(), "a valid edit is refused: {asked:?}");
				{
					let mut next = self.next_prefix;
					let add = (add.into_iter())
						.map(|(path, hidden)| {
							next += 1;
							(next - 1, path, hidden)
						})
						.collect();
					self.next_prefix = next;
					self.edit = Some(Edit {
						remove,
						add,
						at: self.step,
					});
				}
			}
			Op::Main | Op::Mount(_) => {
				self.send(op)?;
				return Ok(());
			}
			Op::Drain => {
				while self.send(&Op::Main)? {}
				return Ok(());
			}
		}
		// The origin feeds its node what changed, as its driver would.
		self.origin.route_node();
		flush(&mut self.writer);
		self.read()
	}

	/// Send one thing the session's key, or the `nth` mount, queued, returning whether there
	/// was one. The key waits while it is held.
	fn send(&mut self, op: &Op) -> Result<bool, TestCaseError> {
		let waiter = kio::Waiter::noop();
		self.answer.main.flush();
		let (source, msg) = match op {
			Op::Main if self.answer.holding() => return Ok(false),
			Op::Main => match self.answer.main.try_wire() {
				Some(msg) => (super::MAIN, msg),
				None => return Ok(false),
			},
			Op::Mount(nth) => {
				let Some(source) = (self.answer.mounts.keys())
					.nth(nth % self.answer.mounts.len().max(1))
					.copied()
				else {
					return Ok(false);
				};
				match self.answer.mounts[&source].stream.poll_wire(&waiter) {
					std::task::Poll::Ready(msg) => (source, msg),
					std::task::Poll::Pending => return Ok(false),
				}
			}
			_ => unreachable!("only a drain sends"),
		};
		(self.answer.sourced(&mut self.writer, source, msg))
			.map_err(|err| TestCaseError::fail(format!("output: {err:?}")))?;
		self.origin.route_node();
		flush(&mut self.writer);
		self.read()?;
		Ok(true)
	}

	/// Read what the answer sent, checking each promise as the peer meets it.
	fn read(&mut self) -> Result<(), TestCaseError> {
		for msg in self.peer.take() {
			match msg {
				AnnounceBroadcast::Start { suffix, identity, .. } => {
					let (shown, _) = self.peer.start(&suffix, &identity);
					// Where the origin holds it: past the mount it is shown beneath, if any.
					let held = match &self.mount {
						Some((at, target)) => match shown.strip_prefix(at) {
							Some(rest) => target.join(&rest).unwrap(),
							None => shown.clone(),
						},
						None => shown.clone(),
					};
					if let Some(claimed) = self.claims.values().find(|held| held.identity == identity) {
						prop_assert!(
							prefixes(SCOPES[claimed.scope]).matches(held.as_str()),
							"{shown} ({identity}) is shown beyond its grant {:?}",
							SCOPES[claimed.scope],
						);
					}
				}
				AnnounceBroadcast::Change { id, .. } => {
					prop_assert!(self.peer.live.contains_key(&id), "a change to {id}, which is not live");
				}
				AnnounceBroadcast::End { id, lost } => {
					let (path, identity) = self.peer.end(id);
					let announced = self.claims.values().any(|held| held.identity == identity);
					prop_assert!(
						lost || !announced,
						"{path} ({identity}) ended as withdrawn while its publisher still announces it"
					);
				}
				AnnounceBroadcast::Ok => {
					let edit = self.edit.take().expect("an ANNOUNCE_OK answers an edit");
					for id in &edit.remove {
						self.synced.remove(id);
					}
					let removed: Vec<Path> = (edit.remove.iter())
						.filter_map(|id| self.prefixes.remove(id))
						.map(|asked| asked.path)
						.collect();
					self.peer.drop_within(&removed);
					for (id, path, hidden) in edit.add {
						self.prefixes.insert(
							id,
							Asked {
								path,
								hidden,
								at: edit.at,
							},
						);
					}
				}
				AnnounceBroadcast::Synced { prefix } => {
					prop_assert!(self.synced.insert(prefix), "a second SYNCED for {prefix}");
					self.synced(prefix)?;
				}
				msg => prop_assert!(false, "a claims-only peer is sent {msg:?}"),
			}
		}
		Ok(())
	}

	/// SYNCED for `id` went out: every claim the grant in effect shows under it, there before
	/// the read that tells it started, has had its Start. That read started with the edit
	/// adding the prefix, or with the latest grant change in effect that read it when the one
	/// before did not. A change that keeps the read only judges again what it told, so a claim
	/// announced after the read started is a live change, whenever it comes.
	fn synced(&self, id: u64) -> Result<(), TestCaseError> {
		let asked = self.prefixes.get(&id).expect("SYNCED names a prefix in effect");
		let effect = self.grants.len() - 1 - self.unanswered();
		// The grant the edit was read under, then each change answered or queued since.
		let first = (self.grants.iter().rposition(|(step, _)| *step <= asked.at))
			.unwrap_or(0)
			.min(effect);
		let views: Vec<View> = (self.grants[first..].iter())
			.map(|(_, grant)| shown(&self.consumer, *grant, &asked.path, asked.hidden))
			.collect();
		let view = |index: usize| &views[index - first];
		let held = self.peer.holds();
		for claim in &view(effect).shown {
			// A change queued behind the one in effect may only take claims away.
			if (effect + 1..self.grants.len()).any(|later| !view(later).shown.contains(claim)) {
				continue;
			}
			let (path, identity) = claim;
			// The read that tells it: the one it lies in, or the one it is presented at.
			let read =
				|index: usize| (view(index).reads.iter()).find(|read| path.has_prefix(read) || read.has_prefix(path));
			let since = (first + 1..=effect)
				.rev()
				.find(|index| read(*index).is_none_or(|read| !view(index - 1).reads.contains(read)))
				.map_or(asked.at, |index| self.grants[index].0);
			let old = (self.claims.values()).any(|held| held.identity == *identity && held.at < since);
			prop_assert!(
				!old || held.contains(claim),
				"SYNCED for {:?} went out before {path} ({identity}) under grant {:?}",
				asked.path,
				self.grants[effect].1.map(|index| GRANTS[index]),
			);
		}
		Ok(())
	}
}

fn run(case: &Case) -> Result<(), TestCaseError> {
	let mut sim = Sim::new(case);
	for (path, scope) in &case.claims {
		sim.apply(&Op::Announce {
			path: *path,
			scope: *scope,
		})?;
	}
	for op in &case.ops {
		sim.apply(op)?;
	}
	// Then everything queued goes out, one side drained before the other.
	loop {
		let mut sent = false;
		if !case.mounts_first {
			while sim.send(&Op::Main)? {
				sent = true;
			}
		}
		for nth in 0..sim.answer.mounts.len() {
			while sim.send(&Op::Mount(nth))? {
				sent = true;
			}
		}
		if !sent && !sim.send(&Op::Main)? {
			break;
		}
	}
	// Once everything is out, every prefix in effect has had its SYNCED.
	for (id, asked) in &sim.prefixes {
		prop_assert!(sim.synced.contains(id), "no SYNCED for {:?} once drained", asked.path);
	}
	rederived(&sim.answer)
}

/// Once everything is out, the answer stands where re-deriving every prefix's reads and every
/// claim from scratch leaves it, so a grant change that visits only what it reaches missed none.
fn rederived(answer: &Answer) -> Result<(), TestCaseError> {
	let mut reads = BTreeSet::new();
	for prefix in answer.prefixes.values() {
		let wanted = (prefix.path.as_ref())
			.map(|path| answer.narrow(answer.regions.as_ref(), path))
			.unwrap_or_default();
		prop_assert_eq!(&prefix.reads, &wanted, "the reads of {:?}", prefix.path);
		reads.extend(wanted);
	}
	prop_assert_eq!(&answer.reads, &reads, "what the session's key reads");
	let keys: BTreeSet<&(Path, Identity)> = answer.told.map.keys().chain(answer.live.map.keys()).collect();
	for key in keys {
		let shown = answer.told.contains_key(key) && answer.shows(&key.0);
		prop_assert_eq!(answer.live.contains_key(key), shown, "whether the peer holds {:?}", key);
	}
	Ok(())
}

/// Runs the cases `MOQ_ANSWER_SEED` and `MOQ_ANSWER_CASES` pick.
#[test]
fn synced_follows_what_the_grant_shows() {
	let setting = |name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
	let seed = setting("MOQ_ANSWER_SEED", 0x616e73);
	let count = setting("MOQ_ANSWER_CASES", 1024) as u32;
	let mut runner = TestRunner::new(Config {
		cases: count,
		rng_seed: RngSeed::Fixed(seed),
		failure_persistence: None,
		..Default::default()
	});
	runner.run(&case(), |case| run(&case)).unwrap();
}

/// Each message `answer` sends once everything queued goes out, the session's key first.
fn sent(answer: &mut Answer, writer: &mut Writer, peer: &mut Peer) -> Vec<AnnounceBroadcast> {
	answer.drain(writer).unwrap();
	flush(writer);
	peer.take()
}

/// A root request under `a` still waiting on the mount at `a` when the grant moves to `b`
/// holds its SYNCED for the initial set of `b`, read in place of `a`.
#[test]
fn a_grant_change_before_synced_holds_it_for_what_is_read_instead() {
	let origin = Hop::new(1).unwrap().produce();
	let _bc = origin.announce("b/c", origin::RouteInfo::new()).unwrap();
	let _cam = origin.announce("s/cam", origin::RouteInfo::new()).unwrap();
	let consumer = origin
		.mount("a", "s")
		.unwrap()
		.scope("", &Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&grant(1));
	let mut answer = Answer::alone_on(consumer, auth.clone());
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	// The session's key answers the edit and sends what it reads of `a` before the mount at
	// `a` sends its initial set; the grant moves meanwhile.
	let mut msgs = Vec::new();
	while let Some(msg) = answer.main.try_wire() {
		answer.output(&mut writer, msg).unwrap();
	}
	auth.handle().authorize(&grant(2));
	answer.poll_permit(&kio::Waiter::noop()).unwrap();
	msgs.extend(sent(&mut answer, &mut writer, &mut peer));
	assert_eq!(events(&mut peer, &msgs), ["b/c", "SYNCED 0"], "{msgs:?}");
}

/// What the peer reads in `msgs`, in order: the path of each Start, and each SYNCED.
fn events(peer: &mut Peer, msgs: &[AnnounceBroadcast]) -> Vec<String> {
	let mut events = Vec::new();
	for msg in msgs {
		match msg {
			AnnounceBroadcast::Start { suffix, identity, .. } => {
				events.push(peer.start(suffix, identity).0.to_string());
			}
			AnnounceBroadcast::End { id, .. } => {
				peer.end(*id);
			}
			AnnounceBroadcast::Synced { prefix } => events.push(format!("SYNCED {prefix}")),
			_ => {}
		}
	}
	events
}

/// A re-price queued before the grant revokes the claim is judged by the new grant, and
/// the claim it hides ends as lost, since its publisher never withdrew it.
#[test]
fn a_change_queued_before_a_revocation_ends_its_claim_as_lost() {
	let origin = Hop::new(1).unwrap().produce();
	let ac = origin.announce("a/c", origin::RouteInfo::new()).unwrap();
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&grant(1));
	let mut answer = Answer::alone_on(origin.consume(), auth.clone());
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	let first = sent(&mut answer, &mut writer, &mut peer);
	let AnnounceBroadcast::Start { identity, .. } = first[1].clone() else {
		panic!("{first:?}");
	};
	ac.update(origin::RouteInfo::new().with_identity(identity, 0).with_cost(5))
		.unwrap();
	origin.route_node();
	auth.handle().authorize(&grant(2));
	answer.poll_permit(&kio::Waiter::noop()).unwrap();
	let revoked = sent(&mut answer, &mut writer, &mut peer);
	let ends: Vec<bool> = (revoked.iter())
		.filter_map(|msg| match msg {
			AnnounceBroadcast::End { lost, .. } => Some(*lost),
			_ => None,
		})
		.collect();
	assert_eq!(ends, [true], "{revoked:?}");
}

/// A claim the old grant hid is started before the SYNCED of a prefix that another read of
/// the change releases first: `a` waits on the mount at `a/drop` when the grant moves from
/// `a/u/z/old` to `a/u/z/new`, and SYNCED for `a` follows `a/u/z/new`, though the read of
/// `a/v` finishes before that of `b`.
#[test]
fn a_grant_change_shows_what_it_keeps_before_synced() {
	let origin = Hop::new(1).unwrap().produce();
	let _new = origin.announce("a/u/z/new", origin::RouteInfo::new()).unwrap();
	let consumer = origin
		.mount("a/drop", "s")
		.unwrap()
		.scope("", &Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	let authorize = |subscribe: &[&str]| {
		auth.handle().authorize(&{
			let mut grant = crate::auth::Grant::default();
			grant.publish = Prefixes::new();
			grant.subscribe = prefixes(subscribe);
			grant.expires = None;
			grant
		})
	};
	authorize(&["a/u/z/old", "a/drop"]);
	let mut answer = Answer::alone_on(consumer, auth.clone());
	let (mut writer, mut peer) = stream();
	answer
		.request(false, Vec::new(), vec![(path("a"), false), (path("b"), false)])
		.unwrap();
	// The session's key answers the edit; the mount at `a/drop` has yet to send its initial set.
	answer.main.flush();
	while let Some(msg) = answer.main.try_wire() {
		answer.output(&mut writer, msg).unwrap();
	}
	flush(&mut writer);
	let first = peer.take();
	assert_eq!(events(&mut peer, &first), ["SYNCED 1"], "{first:?}");

	authorize(&["a/u/z/new", "a/v", "b"]);
	answer.poll_permit(&kio::Waiter::noop()).unwrap();
	let regranted = sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(
		events(&mut peer, &regranted),
		["a/u/z/new", "SYNCED 0"],
		"{regranted:?}"
	);
}

/// What a fresh answer on `consumer` starts for a peer asking for `prefix`: each claim's path
/// and Above, by path.
fn presented(consumer: origin::Consumer, prefix: &str) -> Vec<(String, u64)> {
	let mut answer = Answer::alone(consumer);
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(prefix), false)]).unwrap();
	let mut shown = Vec::new();
	for msg in sent(&mut answer, &mut writer, &mut peer) {
		if let AnnounceBroadcast::Start {
			suffix,
			identity,
			claim,
		} = msg
		{
			let (path, _) = peer.start(&suffix, &identity);
			shown.push((path.to_string(), claim.item.above));
		}
	}
	shown.sort();
	shown
}

/// A claim filed at nested exact paths stays shown at the deeper one when a broadcast takes the
/// path above it, whether the node heard of the claim before or after, and leaves with the claim.
#[test]
fn a_claim_taken_over_at_one_exact_path_stays_at_the_one_beneath() {
	for early in [false, true] {
		let origin = Hop::new(1).unwrap().produce();
		let exact = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
		let claim = exact.announce("", origin::RouteInfo::new()).unwrap();
		if early {
			origin.route_node();
		}
		// A claim lost at `room` waits out the debounce there, unavailable, so only the paths count.
		let shown = || {
			origin.route_node();
			let mut paths: Vec<_> = (presented(origin.consume(), "").into_iter().map(|(path, _)| path)).collect();
			paths.dedup();
			paths
		};
		let room = origin.route("room", origin::RouteOptions::default()).unwrap();
		for _ in 0..2 {
			assert_eq!(shown(), ["room", "room/a/b"], "early {early}: published");
			room.withdraw();
			assert_eq!(shown(), ["room", "room/a/b"], "early {early}: withdrawn");
			room.announce().unwrap();
		}
		drop(claim);
		assert_eq!(shown(), ["room"], "early {early}: claim dropped");
		room.withdraw();
		assert!(shown().is_empty(), "early {early}: all gone");
	}
}

/// The same for a claim of the path itself, kept beneath it by another handle of its identity, at
/// whichever epoch each is.
#[test]
fn a_claim_taken_over_at_its_own_path_stays_at_the_one_beneath() {
	for early in [false, true] {
		for (above, below) in [(0, 0), (1, 0), (0, 1)] {
			let origin = Hop::new(1).unwrap().produce();
			let identity = Identity::random();
			let info = |epoch| origin::RouteInfo::new().with_identity(identity.clone(), epoch);
			let _room = origin.announce("room", info(above)).unwrap();
			let beneath = origin.scope("", &prefixes(&["room/a/b"])).unwrap();
			let _beneath = beneath.announce("room", info(below)).unwrap();
			if early {
				origin.route_node();
			}
			let _taken = origin.route("room", origin::RouteOptions::default()).unwrap();
			origin.route_node();
			let shown = presented(origin.consume(), "");
			assert!(
				shown.contains(&("room/a/b".to_string(), 2)),
				"early {early}, epochs {above} and {below}: {shown:?}"
			);
		}
	}
}

/// A claim its publisher ends is ended at once, though another handle of its identity still has
/// one filed beneath it: only another route taking the path makes it lost.
#[test]
fn a_claim_its_publisher_ends_never_waits_for_one_beneath() {
	let origin = Hop::new(1).unwrap().produce();
	let info = origin::RouteInfo::new().with_identity(Identity::random(), 0);
	let room = origin.announce("room", info.clone()).unwrap();
	let beneath = origin.scope("", &prefixes(&["room/a/b"])).unwrap();
	let _beneath = beneath.announce("room", info).unwrap();
	origin.route_node();
	drop(room);
	origin.route_node();
	let shown = presented(origin.consume(), "");
	assert!(!shown.iter().any(|(path, _)| path == "room"), "{shown:?}");
}

/// A claim another route takes a path from ends there at once, rather than waiting out the
/// debounce of a lost one, unless it was filed beneath that path and still stands there.
#[test]
fn a_claim_taken_over_ends_at_once_with_nothing_filed_beneath() {
	let shown = |origin: &origin::Producer| {
		origin.route_node();
		presented(origin.consume(), "")
	};
	let at = |path: &str, above| (path.to_string(), above);

	// Filed beside the path taken, not beneath it.
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("lobby"), path("room")]).unwrap();
	let _claim = exact.announce("", origin::RouteInfo::new()).unwrap();
	assert_eq!(shown(&origin), [at("lobby", 1), at("room", 1)]);
	let _room = origin.route("room", origin::RouteOptions::default()).unwrap();
	assert_eq!(shown(&origin), [at("lobby", 1), at("room", 0)]);

	// Filed beneath it once, but taken from there before.
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
	let _claim = exact.announce("", origin::RouteInfo::new()).unwrap();
	assert_eq!(shown(&origin), [at("room", 1), at("room/a/b", 3)]);
	let _beneath = origin.route("room/a/b", origin::RouteOptions::default()).unwrap();
	assert_eq!(shown(&origin), [at("room", 1), at("room/a/b", 0)]);
	let _room = origin.route("room", origin::RouteOptions::default()).unwrap();
	assert_eq!(shown(&origin), [at("room", 0), at("room/a/b", 0)]);

	// A claim of its own beneath it, which an end at the path never reaches.
	let origin = Hop::new(1).unwrap().produce();
	let info = origin::RouteInfo::new().with_identity(Identity::random(), 0);
	let wide = origin.scope("", &prefixes(&["room"])).unwrap();
	let _claim = wide.announce("", info.clone()).unwrap();
	let _own = origin.announce("room/a/b", info).unwrap();
	assert_eq!(shown(&origin), [at("room", 1), at("room/a/b", 0)]);
	let _room = origin.route("room", origin::RouteOptions::default()).unwrap();
	assert_eq!(shown(&origin), [at("room", 0), at("room/a/b", 0)]);
}

/// A path where a claim at nested exact paths was filed beneath its prefix, and its identity
/// then claims directly, is no longer counted as filed beneath: another route taking the path
/// above ends the identity's claim there at once, not after the debounce.
#[test]
fn a_claim_filed_beneath_and_then_made_directly_ends_where_another_route_takes_above() {
	for early in [false, true] {
		let origin = Hop::new(1).unwrap().produce();
		let id = Identity::random();
		let info = || origin::RouteInfo::new().with_identity(id.clone(), 0);
		let plain = origin.announce("room", info()).unwrap();
		let exact = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
		let claim = exact.announce("", info()).unwrap();
		if early {
			origin.route_node();
		}
		let direct = origin.announce("room/a/b", info()).unwrap();
		origin.route_node();
		drop(claim);
		let shown = || {
			origin.route_node();
			presented(origin.consume(), "")
		};
		let room = origin.route("room", origin::RouteOptions::default()).unwrap();
		assert_eq!(shown(), [("room".into(), 0), ("room/a/b".into(), 0)], "early {early}");
		drop(room);
		drop(direct);
		drop(plain);
	}
}

/// A producer granted `a/b` that claims `a` is shown at `a/b`, one segment above it, and only
/// within `a/b`: a peer asking beside it is shown nothing a request would fail Unroutable on.
#[test]
fn a_claim_is_shown_no_broader_than_its_grant() {
	let origin = Hop::new(1).unwrap().produce();
	let granted = origin.scope("", &prefixes(&["a/b"])).unwrap();
	let _claim = granted.announce("a", origin::RouteInfo::new()).unwrap();
	origin.route_node();
	assert_eq!(presented(origin.consume(), "a"), [("a/b".to_string(), 1)]);
	assert_eq!(presented(origin.consume(), ""), [("a/b".to_string(), 1)]);
	assert!(presented(origin.consume(), "a/q").is_empty());
	assert_eq!(presented(origin.consume(), "a/b/c"), [("a/b/c".to_string(), 2)]);
}

/// A handle limited to exact `room` shows a lite-07 peer the claims that serve `room`, never one
/// beneath it, though what it asks about and its grant stay the prefix `room`.
#[test]
fn an_exact_scope_shows_no_claim_beneath_its_paths() {
	let origin = Hop::new(1).unwrap().produce();
	let _all = origin.announce("", origin::RouteInfo::new()).unwrap();
	let _room = origin.announce("room", origin::RouteInfo::new()).unwrap();
	let _private = origin.announce("room/private", origin::RouteInfo::new()).unwrap();
	origin.route_node();
	let exact = || origin.consume().scope_exact("", &[path("room")]).unwrap();
	assert_eq!(presented(exact(), ""), [("".to_string(), 0), ("room".to_string(), 0)]);
	// Asked for `room`, the claim of everything is shown there, one segment above it.
	assert_eq!(
		presented(exact(), "room"),
		[("room".to_string(), 0), ("room".to_string(), 1)]
	);
	assert!(presented(exact(), "room/private").is_empty());
	assert!(presented(exact(), "lobby").is_empty());
	// Scoped to the prefix, the peer is shown the claim beneath it too.
	let prefixed = origin.consume().scope("", &prefixes(&["room"])).unwrap();
	assert_eq!(
		presented(prefixed, "room"),
		[
			("room".to_string(), 0),
			("room".to_string(), 1),
			("room/private".to_string(), 0)
		]
	);
}

/// An exact mount shows the claim at its target at its point, never one beneath the target.
#[test]
fn an_exact_mount_shows_no_claim_beneath_its_target() {
	let origin = Hop::new(1).unwrap().produce();
	let _target = origin.announce("t", origin::RouteInfo::new()).unwrap();
	let _beneath = origin.announce("t/b", origin::RouteInfo::new()).unwrap();
	origin.route_node();
	let mounted = || {
		(origin.mount_exact("m", "t").unwrap())
			.scope("", &prefixes(&["m"]))
			.unwrap()
			.consume()
	};
	assert_eq!(presented(mounted(), "m"), [("m".to_string(), 0)]);
	assert_eq!(presented(mounted(), ""), [("m".to_string(), 0)]);
	assert!(presented(mounted(), "m/b").is_empty());
}

/// A mount names the claim beneath its point: filed at its grant beneath the target, it is
/// shown at the same place beneath the mount point.
#[test]
fn a_mount_names_the_claim_at_its_grant() {
	let origin = Hop::new(1).unwrap().produce();
	let granted = origin.scope("", &prefixes(&["t/b"])).unwrap();
	let _claim = granted.announce("t", origin::RouteInfo::new()).unwrap();
	origin.route_node();
	let mounted = || {
		(origin.mount("m", "t").unwrap())
			.scope("", &Prefixes::all())
			.unwrap()
			.consume()
	};
	assert_eq!(presented(mounted(), "m"), [("m/b".to_string(), 1)]);
	assert!(presented(mounted(), "m/q").is_empty());
	assert_eq!(presented(mounted(), "m/b/c"), [("m/b/c".to_string(), 2)]);
}

/// A relay keeps publishers out of its stats prefix, whose broadcasts it publishes itself: a
/// publisher's claim of the root is still shown at the prefix, and the relay's own more
/// specific claims win their paths.
#[kio::test]
async fn the_relays_own_claims_win_its_excluded_prefix() {
	let origin = Hop::new(1).unwrap().produce();
	let publisher = origin.exclude(".stats").unwrap();
	let _claim = publisher.announce("", origin::RouteInfo::new()).unwrap();
	assert!(publisher.route(".stats/evil", origin::RouteOptions::default()).is_err());
	let _stats = origin.route(".stats/node", origin::RouteOptions::default()).unwrap();
	origin.route_node();
	assert_eq!(
		presented(origin.consume(), ".stats"),
		[(".stats".to_string(), 1), (".stats/node".to_string(), 0)]
	);
	// The publisher's claim serves nothing, so only the relay's own broadcast answers.
	origin.consume().request(".stats/node", None).await.unwrap();
}

/// Claims announced in a burst, then withdrawn: the answer gives back the room it grew for
/// them, rather than holding it for as long as the session lives.
const BURST: usize = 1024;

/// Far below room for the whole burst, whatever the table rounds to.
const DRAINED: usize = BURST / 8;

/// Announce [`BURST`] claims on `origin`, answer `answer`'s peer with them, then withdraw
/// them and answer again.
fn burst(origin: &origin::Producer, answer: &mut Answer, writer: &mut Writer, peer: &mut Peer) {
	let claims: Vec<_> = (0..BURST)
		.map(|i| origin.announce(format!("live/{i}"), origin::RouteInfo::new()).unwrap())
		.collect();
	origin.route_node();
	let starts = sent(answer, writer, peer);
	let starts = starts
		.iter()
		.filter(|msg| matches!(msg, AnnounceBroadcast::Start { .. }));
	assert_eq!(starts.count(), BURST);

	drop(claims);
	origin.route_node();
	let ends = sent(answer, writer, peer);
	let ends = ends.iter().filter(|msg| matches!(msg, AnnounceBroadcast::End { .. }));
	assert_eq!(ends.count(), BURST);
}

#[test]
fn withdrawn_claims_give_back_their_room() {
	let origin = Hop::new(1).unwrap().produce();
	let mut answer = Answer::alone(origin.consume());
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	sent(&mut answer, &mut writer, &mut peer);
	burst(&origin, &mut answer, &mut writer, &mut peer);
	assert!(answer.live.map.capacity() <= DRAINED, "{}", answer.live.map.capacity());
}

/// The same for a routing peer, sent the claims under the node's route.
#[test]
fn withdrawn_routed_claims_give_back_their_room() {
	let origin = Hop::new(1).unwrap().produce();
	let port = crate::route::relay::Port {
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		role: crate::route::relay::Role::Routing(crate::route::NodeName {
			relay: 7,
			marked: false,
		}),
	};
	let main = origin.route_node().connect(lite::session_tag(), port).unwrap();
	let mut answer = Answer::new(origin.consume(), crate::auth::Link::new(false), Arc::new(main), true);
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
	sent(&mut answer, &mut writer, &mut peer);
	burst(&origin, &mut answer, &mut writer, &mut peer);
	let sent: Vec<usize> = answer.routes.values().map(|sent| sent.claims.capacity()).collect();
	assert!(!sent.is_empty(), "the node's own route stays");
	assert!(sent.iter().all(|capacity| *capacity <= DRAINED), "{sent:?}");
}

/// However much churn the node queued for a peer that reads nothing, the peer edits one
/// request at a time: a second ANNOUNCE_REQUEST before the first's ANNOUNCE_OK is sent is
/// refused, and once it is sent the next is taken.
#[test]
fn a_backed_up_peer_still_edits_one_request_at_a_time() {
	let origin = Hop::new(1).unwrap().produce();
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&grant(0));
	let mut answer = Answer::alone_on(origin.consume(), auth);
	answer.request(false, Vec::new(), vec![(path("a"), false)]).unwrap();
	let _kept = origin.announce("a/kept", origin::RouteInfo::new()).unwrap();
	for i in 0..500 {
		let churn = origin.announce(format!("a/{i}"), origin::RouteInfo::new()).unwrap();
		origin.route_node();
		drop(churn);
		origin.route_node();
	}
	assert!(
		answer.request(false, Vec::new(), vec![(path("b"), false)]).is_err(),
		"a second edit before the first is answered"
	);
	let (mut writer, mut peer) = stream();
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	// The churn started and went while unsent, so none of it reaches the peer.
	assert_eq!(events(&mut peer, &msgs), ["SYNCED 0", "a/kept"], "{msgs:?}");
	answer.request(false, Vec::new(), vec![(path("b"), false)]).unwrap();
}
