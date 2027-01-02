//! The lite-07 answer checked over random grant changes, claims, mounts, and edits,
//! interleaved with the order its node keys' output is sent in.
//!
//! Two promises, each judged as a peer sees the stream:
//!
//! - When a prefix's SYNCED goes out, every claim the grant in effect shows under it has had
//!   its Start. The grant in effect is the one whose change the session's key answered last;
//!   a change queued behind it may only take claims away. A claim is owed only when it was
//!   there when the read started: the edit adding the prefix, or the grant change in effect.
//!   Replacing another identity at the same path is a live change after that marker.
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
use crate::route::node::Claim;
use crate::{Hop, Identity, Path, Prefix, Prefixes, origin};

/// Where claims are announced: some above what grants and prefixes name, some deeper than a
/// grant reaches, one hidden, and some beneath the mount target `s`.
const PATHS: &[&str] = &["a", "a/x", "a/x/y", "a/.h", "a/m/x", "b", "b/c", "b/c/d", "s", "s/x"];

/// The scopes claims are announced through, which bound what each may serve.
const SCOPES: &[&[&str]] = &[&[""], &["a/x", "b/x"]];

/// The grants the peer gives: widen, narrow, move, and revoke between them, into a hidden region too.
const GRANTS: &[&[&str]] = &[
	&[""],
	&["a"],
	&["b"],
	&["a/x"],
	&["a/x/y"],
	&["a/m"],
	&["a", "b"],
	&["a", "b/c"],
	&["a/.h", "b"],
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
	/// What each Announce ID was last sent as, in the order they started.
	sent: Vec<Claim>,
}

impl Peer {
	fn new(log: &Log) -> Self {
		Self {
			writes: log.writes.clone(),
			cursor: 0,
			decoder: lite::AnnounceDecoder::default(),
			live: BTreeMap::new(),
			sent: Vec::new(),
		}
	}

	/// Every message written since the last call.
	fn take(&mut self) -> Vec<AnnounceBroadcast> {
		let buf = self.writes.lock().unwrap()[self.cursor..].to_vec();
		let mut slice = &buf[..];
		let mut msgs = Vec::new();
		while !slice.is_empty() {
			let msg = crate::coding::decode_buf(&mut slice, Version::Lite07, |r, v| AnnounceBroadcast::decode(r, v));
			let msg = msg.expect("announce message");
			match &msg {
				AnnounceBroadcast::Start { claim, .. } => self.sent.push(claim.clone()),
				AnnounceBroadcast::Change { id, claim } => self.sent[*id as usize] = claim.clone(),
				_ => {}
			}
			msgs.push(msg);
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

	/// Each claim it holds, as it was last sent.
	fn copies(&self) -> BTreeMap<Held, Claim> {
		(self.live.iter())
			.map(|(id, held)| (held.clone(), self.sent[*id as usize].clone()))
			.collect()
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
	shown: BTreeMap<Held, Claim>,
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
		shown: peer.copies(),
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
	/// The grant the answer started from, then each change it asked the node to put in effect,
	/// with its step: the grant it last noticed, then, as changes behind one in flight wait to
	/// be read at once.
	grants: Vec<(usize, Option<usize>)>,
	/// How many of the answer's grant changes `grants` holds.
	recorded: usize,
	/// The grant last given, noticed or not.
	given: Option<usize>,
	/// The grant the answer last noticed.
	noticed: Option<usize>,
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
			recorded: 0,
			given: case.initial,
			noticed: case.initial,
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

	/// Run `f`, which has the answer notice the grant given, recording each grant change it
	/// asks the node for.
	fn queues<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
		self.noticed = self.given;
		let out = f(self);
		self.record();
		out
	}

	/// Record each grant change the answer asked the node for since the last time: the grant it
	/// last noticed.
	fn record(&mut self) {
		for _ in self.recorded..self.answer.regrants {
			self.grants.push((self.step, self.noticed));
		}
		self.recorded = self.answer.regrants;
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
		// A grant change waiting for the one just put in effect is read now.
		self.record();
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
		for claim in view(effect).shown.keys() {
			// A change queued behind the one in effect may only take claims away.
			if (effect + 1..self.grants.len()).any(|later| !view(later).shown.contains_key(claim)) {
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
			let replaced = held
				.iter()
				.any(|(held_path, held_identity)| held_path == path && held_identity != identity);
			let old = !replaced && (self.claims.values()).any(|held| held.identity == *identity && held.at < since);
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
		let expected = shown(&sim.consumer, sim.grants.last().unwrap().1, &asked.path, asked.hidden).shown;
		// As last sent, so a change that never went out shows too.
		let held: BTreeMap<Held, Claim> = (sim.peer.copies().into_iter())
			.filter(|((path, _), _)| path.has_prefix(&asked.path))
			.collect();
		prop_assert_eq!(held, expected, "peer holdings diverged under {:?}", asked.path);
	}
	// Quiet changes have not reached the answer yet. Rebuild from the last
	// grant the simulation saw it queue, independently of its region indexes.
	let effective = sim
		.grants
		.last()
		.unwrap()
		.1
		.map_or_else(Prefixes::all, |i| prefixes(GRANTS[i]));
	rederived(&sim.answer, effective)
}

/// Once everything is out, the answer stands where re-deriving every prefix's reads and every
/// claim from scratch leaves it, so a grant change that visits only what it reaches missed none.
fn rederived(answer: &Answer, expected: Prefixes) -> Result<(), TestCaseError> {
	let regions: BTreeSet<_> = expected
		.iter()
		.filter_map(|prefix| answer.origin.root().join(&Path::new(prefix.as_str()).ok()?).ok())
		.collect();
	prop_assert_eq!(&answer.regions, &regions);
	prop_assert_eq!(answer.shown.prefixes(), expected.intersect(&answer.origin.allowed()));
	let mut reads = BTreeSet::new();
	for prefix in answer.prefixes.values() {
		let wanted = (prefix.path.as_ref())
			.map(|path| answer.narrow(&regions, path))
			.unwrap_or_default();
		prop_assert_eq!(&prefix.reads, &wanted, "the reads of {:?}", prefix.path);
		reads.extend(wanted);
	}
	prop_assert_eq!(&answer.reads, &reads, "what the session's key reads");
	prop_assert!(answer.stale.is_empty(), "claims still to judge: {:?}", answer.stale);
	prop_assert!(
		answer.regrant.is_none(),
		"a grant change still to read: {:?}",
		answer.regrant
	);
	for key in answer.told.all() {
		let held = answer.told.get(&key).expect("listed above");
		prop_assert_eq!(
			held.sent.is_some(),
			answer.shows(&key.0),
			"whether the peer holds {:?}",
			key
		);
	}
	Ok(())
}

/// Runs the cases `MOQ_ANSWER_SEED` and `MOQ_ANSWER_CASES` pick.
#[test]
fn synced_follows_what_the_grant_shows() {
	let setting = |name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
	let seed = setting("MOQ_ANSWER_SEED", 0x616e73);
	let count = setting("MOQ_ANSWER_CASES", 1_024) as u32;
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

/// A claim through a handle limited to exact paths is told to a lite-07 peer at each exact path it
/// is filed at, as many segments above it as it lies beneath the claim's prefix, so the peer ranks
/// each as the claim it is.
#[test]
fn a_claim_through_exact_paths_is_told_at_each_on_lite07() {
	for early in [false, true] {
		let origin = Hop::new(1).unwrap().produce();
		if early {
			origin.route_node();
		}
		let exact = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
		let _claim = exact.claim("room", origin::RouteOptions::default()).unwrap();
		origin.route_node();
		let told = [("room".to_string(), 0), ("room/a/b".to_string(), 2)];
		assert_eq!(presented(origin.consume(), ""), told, "early {early}");
		assert_eq!(presented(origin.consume(), "room"), told, "early {early}");
		// Asked for the prefix between them, only the deeper filing: the one at `room` serves only
		// `room`, so it is not shown at `room/a`.
		assert_eq!(
			presented(origin.consume(), "room/a"),
			[("room/a/b".to_string(), 2)],
			"early {early}"
		);
		// A peer limited to exact `room/a/b` is shown only the filing there.
		let deeper = || origin.consume().scope_exact("", &[path("room/a/b")]).unwrap();
		assert_eq!(presented(deeper(), ""), [("room/a/b".to_string(), 2)], "early {early}");
		// The broadcast takes `room`, and ranks ahead of the claim of the same prefix filed
		// deeper, as any claim does there.
		let _room = exact.route("room", origin::RouteOptions::default()).unwrap();
		origin.route_node();
		assert_eq!(
			presented(origin.consume(), ""),
			[("room".to_string(), 0)],
			"early {early}"
		);
	}
}

/// A peer's claim shown beneath where it was made, as a relay limited to nested exact paths files
/// it at each, serves only the path of each filing, so a peer limited to the deeper path is told
/// it only there.
#[test]
fn a_forwarded_claim_at_nested_exact_paths_is_told_only_where_it_serves() {
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("room/a"), path("room/a/b")]).unwrap();
	let identity = Identity::random();
	let info = |above| {
		let lane = origin::Lane {
			above,
			..Default::default()
		};
		origin::RouteInfo::new()
			.with_identity(identity.clone(), 0)
			.with_lane(lane)
	};
	let _a = exact.forward("room/a", info(1)).unwrap();
	let _b = exact.forward("room/a/b", info(2)).unwrap();
	origin.route_node();
	assert_eq!(
		presented(origin.consume(), ""),
		[("room/a".to_string(), 1), ("room/a/b".to_string(), 2)]
	);
	let deeper = origin.consume().scope_exact("", &[path("room/a/b")]).unwrap();
	assert_eq!(presented(deeper, ""), [("room/a/b".to_string(), 2)]);
}

/// A claim that moves only in how far above its path it is tells the peer so, and says nothing where
/// the session's root clamps both to the same.
#[test]
fn a_claim_moving_only_above_its_path_is_told_where_the_peer_sees_it() {
	for (root, changes) in [("", vec![2, 1]), ("room", vec![])] {
		let origin = Hop::new(1).unwrap().produce();
		let identity = Identity::random();
		let info = |above| {
			let lane = origin::Lane {
				above,
				..Default::default()
			};
			origin::RouteInfo::new()
				.with_identity(identity.clone(), 0)
				.with_lane(lane)
		};
		let claim = origin.forward("room/a", info(1)).unwrap();
		origin.route_node();
		let mut answer = Answer::alone(origin.consume().scope(root, &Prefixes::all()).unwrap());
		let (mut writer, mut peer) = stream();
		answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
		sent(&mut answer, &mut writer, &mut peer);
		let mut told = Vec::new();
		for above in [2, 1] {
			claim.update(info(above)).unwrap();
			origin.route_node();
			for msg in sent(&mut answer, &mut writer, &mut peer) {
				match msg {
					AnnounceBroadcast::Change { claim, .. } => told.push(claim.item.above),
					msg => panic!("only a change is due, not {msg:?}"),
				}
			}
		}
		assert_eq!(told, changes, "rooted at {root:?}");
	}
}

/// A route announced at its own exact path through such a handle, as a peer's broadcast relayed
/// through it is, is told to a lite-07 peer there, as a broadcast is.
#[test]
fn an_announcement_at_its_exact_path_is_told_on_lite07() {
	for early in [false, true] {
		let origin = Hop::new(1).unwrap().produce();
		if early {
			origin.route_node();
		}
		let exact = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
		let _room = exact.announce("room", origin::RouteInfo::new()).unwrap();
		origin.route_node();
		assert_eq!(
			presented(origin.consume(), ""),
			[("room".to_string(), 0)],
			"early {early}"
		);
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

/// A claim through a handle limited to exact `room` is shown through a mount only where it serves
/// what the mount reads: at the point of a mount of `room`, never beneath it, and through an exact
/// mount of a path beneath `room` not at all, as a listing through each mount judges it.
#[test]
fn a_mount_shows_a_claim_only_where_its_exact_producer_serves() {
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("room")]).unwrap();
	let _claim = exact.claim("room", origin::RouteOptions::default()).unwrap();
	origin.route_node();
	let mounted = |at: &str, exact: bool| {
		let mounted = match exact {
			true => origin.mount_exact(at, "room/private").unwrap(),
			false => origin.mount(at, "room").unwrap(),
		};
		mounted.scope("", &prefixes(&[at])).unwrap().consume()
	};
	assert_eq!(presented(mounted("view", false), "view"), [("view".to_string(), 0)]);
	assert!(presented(mounted("view", false), "view/private").is_empty());
	assert!(presented(mounted("private", true), "private").is_empty());
	assert!(presented(mounted("private", true), "").is_empty());

	// An exact mount reads its target alone: a route at `room` serving a path beneath the target,
	// but not the target, is not shown at its point either.
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("room"), path("room/private/x")]).unwrap();
	let _room = exact.announce("room", origin::RouteInfo::new()).unwrap();
	origin.route_node();
	let mounted = || {
		(origin.mount_exact("private", "room/private").unwrap())
			.scope("", &prefixes(&["private"]))
			.unwrap()
			.consume()
	};
	assert!(presented(mounted(), "private").is_empty());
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

/// An embedder reserves a stats prefix by excluding it from a publisher's origin. The
/// publisher's claim of the root is still shown at the prefix, and the embedder's more
/// specific claims win their paths.
#[kio::test]
async fn the_embedders_own_claims_win_its_excluded_prefix() {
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
	assert!(answer.told.paths.is_empty(), "every claim ended");
	assert!(
		answer.told.identities.capacity() <= DRAINED,
		"{}",
		answer.told.identities.capacity()
	);
}

/// The same for a routing peer, sent the claims under the node's route.
#[test]
fn withdrawn_routed_claims_give_back_their_room() {
	let origin = Hop::new(1).unwrap().produce();
	let port = crate::route::relay::Port {
		min_rtt: None,
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		reach: false,
		role: crate::route::relay::Role::Routing(crate::route::NodeName {
			relay: crate::NodeId::new(7).unwrap(),
			marked: false,
		}),
	};
	let main = origin.route_node().connect(crate::route::session_tag(), port).unwrap();
	let mut answer = Answer::new(
		Arc::new(origin.consume()),
		crate::auth::Link::new(false),
		Arc::new(main),
		crate::session::Slots::default(),
		true,
	);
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
	assert_eq!(events(&mut peer, &msgs), ["a/kept", "SYNCED 0"], "{msgs:?}");
	answer.request(false, Vec::new(), vec![(path("b"), false)]).unwrap();
}

/// A claim told above several of the peer's prefixes takes one of the session's announcements for
/// each, until it or the prefix goes. Past the limit, the session closes.
#[test]
fn a_claim_above_many_prefixes_is_charged_for_each() {
	let origin = Hop::new(1).unwrap().produce();
	let mut answer = Answer::alone(origin.consume());
	let slots = crate::session::Slots::new(8);
	(answer.announces, answer.charge) = (slots.clone(), slots.empty());
	let (mut writer, mut peer) = stream();
	let add = |range: std::ops::Range<usize>| range.map(|i| (path(&format!("a/{i}")), false)).collect();
	answer.request(false, Vec::new(), add(0..4)).unwrap();
	let _inside: Vec<_> = (0..20)
		.map(|i| origin.announce(format!("a/1/{i}"), origin::RouteInfo::new()).unwrap())
		.collect();
	sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(
		slots.available(),
		8,
		"one within a prefix is no more than the claim itself"
	);

	let announce = || origin.announce("a", origin::RouteInfo::new()).unwrap();
	let first = announce();
	origin.route_node();
	sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(slots.available(), 4);
	drop(first);
	origin.route_node();
	sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(slots.available(), 8);

	let _again = announce();
	origin.route_node();
	answer.request(false, Vec::new(), add(4..8)).unwrap();
	sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(slots.available(), 0);
	answer.request(false, vec![0, 1], add(8..9)).unwrap();
	sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(slots.available(), 1);

	answer.request(false, Vec::new(), add(9..11)).unwrap();
	assert!(matches!(answer.drain(&mut writer), Err(crate::Error::TooManyRequests)));
	drop(answer);
	assert_eq!(slots.available(), 8);
}

#[test]
fn superseded_grants_neither_sync_early_nor_restart_surviving_claims() {
	let origin = Hop::new(1).unwrap().produce();
	let _claims: Vec<_> = (0..80)
		.map(|i| origin.announce(format!("a/x/{i}"), origin::RouteInfo::new()).unwrap())
		.collect();
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&grant(1));
	let mut answer = Answer::alone_on(origin.consume(), auth.clone());
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	answer.main.flush();
	let change = |answer: &mut Answer, index| {
		auth.handle().authorize(&grant(index));
		answer.poll_permit(&kio::Waiter::noop()).unwrap();
	};
	change(&mut answer, 3);
	let initial = sent(&mut answer, &mut writer, &mut peer);
	let seen = events(&mut peer, &initial);
	assert_eq!(seen.len(), 81);
	assert_eq!(seen.last().unwrap(), "SYNCED 0");
	change(&mut answer, 1);
	change(&mut answer, 3);
	let again = sent(&mut answer, &mut writer, &mut peer);
	assert!(again.is_empty(), "{again:?}");
}

/// What the peer reads in `msgs`, in order: `+path` for each Start, `-path` for each End, and
/// each SYNCED, applying them to `peer`.
fn moves(peer: &mut Peer, msgs: &[AnnounceBroadcast]) -> Vec<String> {
	let mut moves = Vec::new();
	for msg in msgs {
		match msg {
			AnnounceBroadcast::Start { suffix, identity, .. } => {
				moves.push(format!("+{}", peer.start(suffix, identity).0));
			}
			AnnounceBroadcast::End { id, lost } => {
				let (path, _) = peer.end(*id);
				assert!(lost, "{path} ends as withdrawn while still announced");
				moves.push(format!("-{path}"));
			}
			AnnounceBroadcast::Change { id, .. } => moves.push(format!("~{}", peer.live[id].0)),
			AnnounceBroadcast::Synced { prefix } => moves.push(format!("SYNCED {prefix}")),
			msg => moves.push(format!("{msg:?}")),
		}
	}
	moves
}

/// A peer reading the root under a grant of `a`, with claims at `a`, at `a/live` and beneath it
/// (one hidden), at `a/other`, and through a mount at `a/live/cam`: the answer, its writer, the
/// peer, and the claims and mount it holds.
struct Moving {
	answer: Answer,
	auth: crate::auth::Link,
	writer: Writer,
	peer: Peer,
	_claims: Vec<crate::model::AnnounceProducer>,
	_origin: origin::Producer,
}

impl Moving {
	fn new() -> Self {
		let origin = Hop::new(1).unwrap().produce();
		let claims = (["a", "a/live", "a/live/x", "a/live/.h", "a/other", "s/feed"].into_iter())
			.map(|path| origin.announce(path, origin::RouteInfo::new()).unwrap())
			.collect();
		let consumer = (origin.mount("a/live/cam", "s").unwrap())
			.scope("", &Prefixes::all())
			.unwrap()
			.consume();
		let auth = crate::auth::Link::new(false);
		auth.handle().authorize(&grant(1));
		let mut answer = Answer::alone_on(consumer, auth.clone());
		let (mut writer, mut peer) = stream();
		answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
		let msgs = sent(&mut answer, &mut writer, &mut peer);
		let mut held = moves(&mut peer, &msgs);
		held.sort();
		assert_eq!(
			held,
			[
				"+a",
				"+a/live",
				"+a/live/cam/feed",
				"+a/live/x",
				"+a/other",
				"Ok",
				"SYNCED 0"
			],
		);
		Self {
			answer,
			auth,
			writer,
			peer,
			_claims: claims,
			_origin: origin,
		}
	}

	/// The grant moves to `subscribe`, which the answer notices.
	fn regrant(&mut self, subscribe: &[&str]) {
		let mut grant = crate::auth::Grant::default();
		grant.subscribe = prefixes(subscribe);
		self.auth.handle().authorize(&grant);
		self.answer.poll_permit(&kio::Waiter::noop()).unwrap();
	}

	/// Everything queued goes out: what the peer reads.
	fn send(&mut self) -> Vec<String> {
		let msgs = sent(&mut self.answer, &mut self.writer, &mut self.peer);
		moves(&mut self.peer, &msgs)
	}

	/// The mounts the answer reads, by the key reading each: what the session's key reads that
	/// each lies beneath or above, and what it reads of its target for that.
	fn mounts(&self) -> Vec<(super::Source, Vec<(Path, Path)>)> {
		(self.answer.mounts.iter())
			.map(|(source, mount)| (*source, mount.reads.clone().into_iter().collect()))
			.collect()
	}
}

/// Narrowing the grant from `a` to `a/live` ends only what lies beside `a/live` and presents the
/// claim of `a` there instead; widening it back undoes just that. What both show, the claims
/// beneath `a/live` and those read through the mount there, is never sent again, and the mount
/// is read through the same key throughout. What goes, goes before what comes.
#[test]
fn a_grant_moving_within_a_read_sends_only_what_moves() {
	let mut moving = Moving::new();
	let mounts = moving.mounts();
	moving.regrant(&["a/live"]);
	assert_eq!(moving.send(), ["-a", "-a/other", "+a/live"]);
	assert_eq!(moving.mounts(), [(mounts[0].0, vec![(path("a/live"), path("s"))])]);
	moving.regrant(&["a"]);
	assert_eq!(moving.send(), ["-a/live", "+a", "+a/other"]);
	assert_eq!(moving.mounts(), mounts);
	// Each held what the other did, the peer holds what it did before either.
	let mut held: Vec<String> = moving.peer.live.values().map(|(path, _)| path.to_string()).collect();
	held.sort();
	assert_eq!(held, ["a", "a/live", "a/live/cam/feed", "a/live/x", "a/other"]);
}

/// Grant changes queued behind one still being put in effect are read once, at their net
/// change, however many: the node holds no snapshot for each while the peer reads nothing.
#[test]
fn grant_changes_behind_one_in_flight_read_once_at_their_net_change() {
	let mut moving = Moving::new();
	moving.regrant(&["a/live"]);
	for _ in 0..8 {
		moving.regrant(&["a"]);
		moving.regrant(&["a/live"]);
	}
	moving.regrant(&["a"]);
	assert_eq!(
		moving.send(),
		["-a", "-a/other", "+a/live", "-a/live", "+a", "+a/other"]
	);
	assert!(moving.answer.stale.is_empty() && moving.answer.regrant.is_none());
}

/// A grant change before the prefix's SYNCED asks the mount beneath its new read for what it
/// already reads, so the SYNCED follows a claim the mount took in after its first initial set.
#[test]
fn a_grant_change_before_synced_waits_for_what_its_mounts_queued() {
	run(&Case {
		mount: 1,
		handle: 0,
		initial: None,
		claims: vec![],
		ops: vec![
			Op::Edit {
				remove: 0,
				add: vec![(0, false)],
			},
			Op::Main,
			Op::Announce { path: 8, scope: 0 },
			Op::Grant(6),
			Op::Main,
			Op::Quiet(0),
			Op::Drain,
		],
		mounts_first: false,
	})
	.unwrap();
}

/// A prefix the peer removes before its SYNCED gets none: the removal retires the unsent claims
/// of its reads once the backed-up queue coalesces, even those queued before what releases it.
#[test]
fn a_prefix_removed_before_synced_gets_none() {
	run(&Case {
		mount: 0,
		handle: 0,
		initial: None,
		claims: vec![(5, 0), (3, 0), (2, 0)],
		ops: vec![
			Op::Edit {
				remove: 0,
				add: vec![(0, false)],
			},
			Op::Announce { path: 0, scope: 0 },
			Op::Grant(2),
			Op::Grant(0),
			Op::Announce { path: 4, scope: 0 },
			Op::Grant(3),
			Op::Main,
			Op::Grant(0),
			Op::Grant(1),
			Op::Grant(2),
			Op::Edit {
				remove: 0b0101_1011,
				add: vec![],
			},
		],
		mounts_first: false,
	})
	.unwrap();
}

/// A grant change before the peer's next edit is in effect by that edit's ANNOUNCE_OK, though
/// another, queued behind the edit, is still to come.
#[test]
fn a_grant_change_is_in_effect_by_the_next_announce_ok() {
	let mut moving = Moving::new();
	moving.regrant(&["a/live"]);
	moving.answer.request(false, Vec::new(), Vec::new()).unwrap();
	moving.regrant(&["a/live", "b"]);
	assert_eq!(moving.send(), ["-a", "-a/other", "+a/live", "Ok"]);
	assert!(moving.answer.stale.is_empty() && moving.answer.regrant.is_none());
}

/// Narrowing the grant beneath a mount point narrows what the mount reads of its target in
/// place, through the same key: only what lies beside the narrower read ends, and widening it
/// back starts just that again.
#[test]
fn a_grant_moving_within_a_mount_reshapes_it_in_place() {
	let origin = Hop::new(1).unwrap().produce();
	let _claims: Vec<_> = (["s/live/x", "s/live/y", "s/other"].into_iter())
		.map(|path| origin.announce(path, origin::RouteInfo::new()).unwrap())
		.collect();
	let consumer = (origin.mount("a", "s").unwrap())
		.scope("", &Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	let regrant = |answer: &mut Answer, subscribe: &[&str]| {
		let mut grant = crate::auth::Grant::default();
		grant.subscribe = prefixes(subscribe);
		auth.handle().authorize(&grant);
		answer.poll_permit(&kio::Waiter::noop()).unwrap();
	};
	auth.handle().authorize(&grant(1));
	let mut answer = Answer::alone_on(consumer, auth.clone());
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	let mut held = moves(&mut peer, &msgs);
	held.sort();
	assert_eq!(held, ["+a/live/x", "+a/live/y", "+a/other", "Ok", "SYNCED 0"]);
	let reads = |answer: &Answer| -> Vec<(super::Source, Vec<(Path, Path)>)> {
		(answer.mounts.iter())
			.map(|(source, mount)| (*source, mount.reads.clone().into_iter().collect()))
			.collect()
	};
	let before = reads(&answer);
	assert_eq!(before.len(), 1);
	regrant(&mut answer, &["a/live"]);
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(moves(&mut peer, &msgs), ["-a/other"]);
	assert_eq!(reads(&answer), [(before[0].0, vec![(path("a/live"), path("s/live"))])]);
	regrant(&mut answer, &["a"]);
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(moves(&mut peer, &msgs), ["+a/other"]);
	assert_eq!(reads(&answer), before);
}

/// A peer that reads nothing while its edit continues over many parts, as the grant keeps
/// changing, queues no grant change per part: only the last part, where the edit takes effect,
/// reads the grant, at its net change.
#[test]
fn an_edit_continuing_over_parts_reads_the_grant_once() {
	let mut moving = Moving::new();
	let before = moving.answer.regrants;
	let authorize = |moving: &mut Moving, subscribe: &[&str]| {
		let mut grant = crate::auth::Grant::default();
		grant.subscribe = prefixes(subscribe);
		moving.auth.handle().authorize(&grant);
	};
	for n in 0..16 {
		authorize(&mut moving, if n % 2 == 0 { &["a/live"] } else { &["a"] });
		moving.answer.request(true, Vec::new(), Vec::new()).unwrap();
	}
	assert_eq!(moving.answer.regrants, before, "no part but the last reads the grant");
	authorize(&mut moving, &["a/live"]);
	moving.answer.request(false, Vec::new(), Vec::new()).unwrap();
	assert_eq!(moving.answer.regrants, before + 1, "the last part reads it once");
	assert_eq!(moving.send(), ["-a", "-a/other", "+a/live", "Ok"]);
}

/// A mount beneath several granted regions is read through one key for all of them. Dropping
/// one region ends only what lies there and keeps reading the rest in place, and restoring it
/// starts just that again.
#[test]
fn a_mount_keeps_the_regions_a_grant_change_leaves() {
	let origin = Hop::new(1).unwrap().produce();
	let _claims: Vec<_> = (["s/live/x", "s/other", "s/rest"].into_iter())
		.map(|path| origin.announce(path, origin::RouteInfo::new()).unwrap())
		.collect();
	let consumer = (origin.mount("a", "s").unwrap())
		.scope("", &Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	let authorize = |subscribe: &[&str]| {
		let mut grant = crate::auth::Grant::default();
		grant.subscribe = prefixes(subscribe);
		auth.handle().authorize(&grant);
	};
	let regrant = |answer: &mut Answer, subscribe: &[&str]| {
		authorize(subscribe);
		answer.poll_permit(&kio::Waiter::noop()).unwrap();
	};
	authorize(&["a/live", "a/other"]);
	let mut answer = Answer::alone_on(consumer, auth.clone());
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	let mut held = moves(&mut peer, &msgs);
	held.sort();
	assert_eq!(held, ["+a/live/x", "+a/other", "Ok", "SYNCED 0"]);
	let reads = |answer: &Answer| -> Vec<(super::Source, Vec<(Path, Path)>)> {
		(answer.mounts.iter())
			.map(|(source, mount)| (*source, mount.reads.clone().into_iter().collect()))
			.collect()
	};
	let before = reads(&answer);
	assert_eq!(
		before.iter().map(|(_, reads)| reads.clone()).collect::<Vec<_>>(),
		[vec![
			(path("a/live"), path("s/live")),
			(path("a/other"), path("s/other"))
		]],
	);
	regrant(&mut answer, &["a/live"]);
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(moves(&mut peer, &msgs), ["-a/other"]);
	assert_eq!(reads(&answer), [(before[0].0, vec![(path("a/live"), path("s/live"))])]);
	regrant(&mut answer, &["a/live", "a/rest"]);
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(moves(&mut peer, &msgs), ["+a/rest"]);
	regrant(&mut answer, &["a/live", "a/other"]);
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	assert_eq!(moves(&mut peer, &msgs), ["-a/rest", "+a/other"]);
	assert_eq!(reads(&answer), before);
}

/// Facts of a route of `identity`, `above` segments above where it is filed.
fn lowered(identity: &Identity, above: u8) -> origin::RouteInfo {
	let lane = origin::Lane {
		above,
		..Default::default()
	};
	origin::RouteInfo::new()
		.with_identity(identity.clone(), 0)
		.with_lane(lane)
}

/// A running answer on `consumer` for a peer asking for everything, once it settles.
fn running(consumer: origin::Consumer) -> (Answer, Writer, Peer) {
	let mut answer = Answer::alone(consumer);
	let (mut writer, mut peer) = stream();
	answer.request(false, Vec::new(), vec![(path(""), false)]).unwrap();
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	read(&mut peer, &msgs);
	(answer, writer, peer)
}

/// Apply `msgs` to `peer`: a claim here may end as withdrawn, as its publisher does withdraw it.
fn read(peer: &mut Peer, msgs: &[AnnounceBroadcast]) {
	for msg in msgs {
		match msg {
			AnnounceBroadcast::Start { suffix, identity, .. } => _ = peer.start(suffix, identity),
			AnnounceBroadcast::End { id, .. } => _ = peer.end(*id),
			_ => {}
		}
	}
}

/// The paths the peer holds a claim at, sorted.
fn held(peer: &Peer) -> Vec<String> {
	peer.holds().iter().map(|(path, _)| path.to_string()).collect()
}

/// A filing that serves only its own path is told to a peer that may ask only beneath it exactly
/// while a covering copy of the same identity serves that, through a mount too, though the
/// filing's own claim never changes.
#[test]
fn a_covering_copy_moves_the_claim_beneath_it() {
	for mounted in [false, true] {
		let origin = Hop::new(1).unwrap().produce();
		let exact = origin.scope_exact("", &[path("room/a"), path("room/a/b")]).unwrap();
		let covering = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
		let identity = Identity::random();
		let _alone = exact.forward("room/a", lowered(&identity, 1)).unwrap();
		origin.route_node();
		let (consumer, at) = match mounted {
			true => (origin.mount("m", "room").unwrap().consume(), "m"),
			false => (origin.consume(), "room"),
		};
		let reader = consumer.scope_exact("", &[path(&format!("{at}/a/b"))]).unwrap();
		let (mut answer, mut writer, mut peer) = running(reader);
		assert!(held(&peer).is_empty(), "mounted {mounted}");

		let copy = covering.announce("room", lowered(&identity, 0)).unwrap();
		origin.route_node();
		let msgs = sent(&mut answer, &mut writer, &mut peer);
		read(&mut peer, &msgs);
		assert_eq!(held(&peer), [at.to_string(), format!("{at}/a")], "mounted {mounted}");

		drop(copy);
		origin.route_node();
		let msgs = sent(&mut answer, &mut writer, &mut peer);
		// Its publisher never ended the filing, so it is lost to the peer.
		let lost = msgs
			.iter()
			.filter(|msg| matches!(msg, AnnounceBroadcast::End { lost: true, .. }));
		assert_eq!(lost.count(), 1, "mounted {mounted}: {msgs:?}");
		read(&mut peer, &msgs);
		assert!(held(&peer).is_empty(), "mounted {mounted}");
	}
}

/// A covering copy whose Above starts limiting it to its own path stops serving what lies beneath,
/// and serves it again once that is lifted.
#[test]
fn an_above_change_moves_the_claim_beneath_it() {
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("room/a"), path("room/a/b")]).unwrap();
	let covering = origin.scope_exact("", &[path("room"), path("room/a/b")]).unwrap();
	let identity = Identity::random();
	let _alone = exact.forward("room/a", lowered(&identity, 1)).unwrap();
	let copy = covering.announce("room", lowered(&identity, 0)).unwrap();
	origin.route_node();
	let reader = origin.consume().scope_exact("", &[path("room/a/b")]).unwrap();
	let (mut answer, mut writer, mut peer) = running(reader);
	assert_eq!(held(&peer), ["room", "room/a"]);
	for (above, shown) in [(1, vec![]), (0, vec!["room", "room/a"])] {
		copy.update(lowered(&identity, above)).unwrap();
		origin.route_node();
		let msgs = sent(&mut answer, &mut writer, &mut peer);
		read(&mut peer, &msgs);
		assert_eq!(held(&peer), shown, "above {above}");
	}
}

/// A claim its publisher ends is told as ended, not lost, though another copy covering it, which
/// serves the peer nothing, stays and the origin lets go of the claim before the node ends it.
#[test]
fn a_claim_ended_beneath_an_unserving_copy_is_not_lost() {
	for mounted in [false, true] {
		let origin = Hop::new(1).unwrap().produce();
		let identity = Identity::random();
		let covering = origin.scope_exact("", &[path("room")]).unwrap();
		let _covering = covering.announce("room", lowered(&identity, 0)).unwrap();
		let claim = origin.announce("room/a/b", lowered(&identity, 0)).unwrap();
		origin.route_node();
		let (consumer, at) = match mounted {
			true => (origin.mount("m", "room").unwrap().consume(), "m/a/b"),
			false => (origin.consume(), "room/a/b"),
		};
		let reader = consumer.scope_exact("", &[path(at)]).unwrap();
		let (mut answer, mut writer, mut peer) = running(reader);
		assert_eq!(held(&peer), [at], "mounted {mounted}");
		drop(claim);
		assert!(
			sent(&mut answer, &mut writer, &mut peer).is_empty(),
			"mounted {mounted}"
		);
		origin.route_node();
		let msgs = sent(&mut answer, &mut writer, &mut peer);
		assert!(
			matches!(msgs[..], [AnnounceBroadcast::End { lost: false, .. }]),
			"mounted {mounted}: {msgs:?}"
		);
	}
}

/// A claim the node tells before the origin holds a route of it is judged once it does, and not
/// told again for the moment between the origin letting go of it and the node ending it.
#[test]
fn a_claim_told_before_the_origin_holds_it_is_judged_once_it_does() {
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.scope_exact("", &[path("room/a"), path("room/a/b")]).unwrap();
	let identity = Identity::random();
	let node = origin.route_node();
	let reader = origin.consume().scope_exact("", &[path("room/a/b")]).unwrap();
	let (mut answer, mut writer, mut peer) = running(reader);
	let claim = crate::route::node::Claim {
		min_rtt: None,
		hops: None,
		item: crate::route::node::Attr::new(0).with_above(1),
		cost: 0,
		priority: 0,
		draining: false,
		unavailable: false,
		chain: Default::default(),
		marked: false,
	};
	node.own_batch([(
		Default::default(),
		(path("room/a"), identity.clone()),
		super::Change::Live(claim),
	)]);
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	read(&mut peer, &msgs);
	assert_eq!(held(&peer), ["room/a"]);

	let filing = exact.forward("room/a", lowered(&identity, 1)).unwrap();
	let msgs = sent(&mut answer, &mut writer, &mut peer);
	read(&mut peer, &msgs);
	assert!(held(&peer).is_empty());

	drop(filing);
	assert!(sent(&mut answer, &mut writer, &mut peer).is_empty());
	origin.route_node();
	assert!(sent(&mut answer, &mut writer, &mut peer).is_empty());
}

/// What the peer of `answer` holds, less the claims the origin has let go of: the node holds on to
/// one another identity displaced, and what it was last judged stands.
fn judged(answer: &Answer, peer: &Peer) -> BTreeSet<Held> {
	(peer.holds().into_iter()).filter(|key| answer.holds(key)).collect()
}

/// Whatever routes of two identities come, go and move over nested exact paths, a running answer
/// tells just what a fresh one does.
#[test]
fn a_running_answer_tells_what_a_fresh_one_does() {
	const AT: &[&str] = &["", "room", "room/a", "room/a/b"];
	/// The exact paths a route is limited to, none for all.
	const LIMITS: &[&[&str]] = &[
		&[],
		&["room/a/b"],
		&["room/a", "room/a/b"],
		&["room", "room/a", "room/a/b"],
	];
	/// A step: which route slot, whether it leaves, its limit, its Above, and whether the answer
	/// runs before the node hears.
	type Step = (usize, bool, usize, u8, bool);
	let step = (0..2 * AT.len(), any::<bool>(), 0..LIMITS.len(), 0u8..2, any::<bool>());
	let cases = (0..3usize, prop::collection::vec(step, 1..24));
	let mut runner = TestRunner::new(Config {
		cases: 1024,
		rng_seed: RngSeed::Fixed(0x116d),
		failure_persistence: None,
		..Default::default()
	});
	let check = |(reader, steps): (usize, Vec<Step>)| {
		let origin = Hop::new(1).unwrap().produce();
		let consumer = || match reader {
			0 => origin.consume().scope_exact("", &[path("room/a/b")]).unwrap(),
			1 => origin.consume().scope("", &prefixes(&["room/a"])).unwrap(),
			_ => (origin.mount("m", "room").unwrap().consume())
				.scope_exact("", &[path("m/a/b")])
				.unwrap(),
		};
		let identities: [Identity; 2] = ["i1", "i2"].map(|name| name.parse().unwrap());
		let (mut answer, mut writer, mut peer) = running(consumer());
		let mut routes = BTreeMap::new();
		for (slot, leaves, limit, above, early) in steps {
			let at = AT[slot % AT.len()];
			let info = lowered(&identities[slot / AT.len()], above.min(path(at).parts().count() as u8));
			if leaves {
				// Ended, as the node holds on to a claim that is only lost.
				if let Some(route) = routes.remove(&slot) {
					let route: origin::Claim = route;
					route.ended();
				}
			} else if let Some(route) = routes.get(&slot) {
				route.update(info).unwrap();
			} else {
				let limits: Vec<Path> = LIMITS[limit].iter().map(|at| path(at)).collect();
				let producer = match limits.is_empty() {
					true => origin.clone(),
					false => origin.scope_exact("", &limits).unwrap(),
				};
				if let Ok(route) = producer.forward(at, info) {
					routes.insert(slot, route);
				}
			}
			if early {
				let msgs = sent(&mut answer, &mut writer, &mut peer);
				read(&mut peer, &msgs);
			}
			origin.route_node();
			let msgs = sent(&mut answer, &mut writer, &mut peer);
			read(&mut peer, &msgs);
			let (fresh, _, fresh_peer) = running(consumer());
			prop_assert_eq!(judged(&answer, &peer), judged(&fresh, &fresh_peer));
		}
		Ok(())
	};
	runner.run(&cases, check).unwrap();
}

#[test]
fn lite07_skips_route_and_scoped_claim_changes_it_cannot_encode() {
	use crate::route::{
		NodeName,
		node::{Attr, Change},
		relay::Offer,
	};
	let origin = Hop::new(1).unwrap().produce();
	let (mut answer, mut writer, mut peer) = running(origin.consume());
	let remote = NodeName::new(crate::NodeId::new(2).unwrap());
	let mut offer = Offer::own(remote, remote, false).unwrap();
	let key = (path("cam"), Identity::random());
	let mut claim = Claim {
		item: Attr::new(1),
		cost: 1,
		priority: 0,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
		hops: Some(1),
		min_rtt: Some(7),
	};
	for (floor, expected) in [(1, 4), (1, 0), (2, 4)] {
		answer.route(&mut writer, remote, Some(offer.clone())).unwrap();
		answer
			.claims(
				&mut writer,
				remote,
				vec![(key.clone(), Change::Live(claim.clone()))],
				floor,
			)
			.unwrap();
		answer
			.announce(&mut writer, super::MAIN, key.clone(), Change::Live(claim.clone()))
			.unwrap();
		flush(&mut writer);
		assert_eq!(peer.take().len(), expected);
		offer.min_rtt = None;
		claim.hops = None;
		claim.min_rtt = None;
		if expected == 0 {
			offer.draining = true;
			claim.draining = true;
		}
	}
}
