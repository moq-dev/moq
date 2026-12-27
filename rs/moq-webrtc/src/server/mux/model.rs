//! Project the shared socket onto one contested address and up to three sessions, enough for
//! a holder, a peer that re-offers and a session that only signs requests, or two re-offers.
//! Sessions are numbered in the order they registered, which decides between two that the address
//! proved, until [`CONSENT`] passes. ICE can connect at any step. One unanswered check per session
//! suffices: the address either answers it or not. The production capacities are exercised by
//! forcing this address or check out of them.

use std::num::NonZeroUsize;
use std::sync::LazyLock;

use klaw::{Disabled, Machine};

use super::*;

const NAMES: [&str; 3] = ["one", "two", "three"];
const PASSWORDS: [&str; 3] = ["peer-one", "peer-two", "peer-three"];

fn addr(port: u16) -> SocketAddr {
	([127, 0, 0, 1], port).into()
}

/// The contested address.
fn contested() -> SocketAddr {
	addr(1)
}

/// The time of every step. A proof was given at it, or some [`CONSENT`]s before.
static NOW: LazyLock<Instant> = LazyLock::new(|| Instant::now().saturating_add(AGES * CONSENT));
/// More than a proof's age can reach before [`State::observe`] caps it.
const AGES: u32 = 4;

fn proof(entry: Arc<Entry>, age: u32) -> Proof {
	let at = (0..age).fold(*NOW, |at, _| at.checked_sub(CONSENT).unwrap());
	Proof { entry, at }
}

fn creds(i: usize) -> IceCreds {
	IceCreds {
		ufrag: NAMES[i].into(),
		pass: format!("key-{i}"),
	}
}

fn encode(msg: StunMessage<'_>, key: Option<&[u8]>) -> Vec<u8> {
	let mut buf = vec![0; 256];
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let len = msg.to_bytes(key, &mut buf, |k, p| hmac.sha1_hmac(k, p)).unwrap();
	buf.truncate(len);
	buf
}

/// The transaction ID of session `i`'s check, or of another one. A fixed STUN indication
/// supplies a deterministic one.
fn id(i: usize) -> TransId {
	let mut msg = [i as u8; 20];
	msg[..8].copy_from_slice(&[0, 0x11, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
	StunMessage::parse(&msg).unwrap().trans_id()
}

/// Requests for each session, by [`Signature`].
static REQUESTS: LazyLock<[[Vec<u8>; 3]; 3]> = LazyLock::new(|| {
	std::array::from_fn(|i| {
		let username = format!("{}:peer", NAMES[i]);
		let msg = StunMessage::binding_request(&username, id(0), true, 0, 1, false);
		[
			encode(msg, Some(creds(i).pass.as_bytes())),
			encode(msg, Some(b"wrong")),
			encode(msg, None),
		]
	})
});

/// What the table does wrong, to see that a rule notices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Fault {
	None,
	/// A signed request proves the peer is there.
	RequestProves,
	/// Any successful answer proves the peer is there, whoever signed it.
	AnyoneProves,
	/// A proved session takes the address before its ICE connects.
	ProofConnects,
	/// A request for a held address waits for the holder to end.
	RequestInherits,
	/// The first answer to a check uses it up, whoever signed it.
	AnyAnswerSettles,
	/// Requests from other addresses push out one that the session's peer proved.
	RequestsEvict,
	/// A proof never goes stale.
	ProofsLast,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Sess {
	/// The session still reads its inbox. Closed, it only waits for its registration to drop.
	open: bool,
	// What the table lists.
	checked: bool,
	listed: bool,
	// What happened, never read back from the table.
	/// Its check to the address awaits its peer's answer.
	sent: bool,
	/// The address answered it, and no other session's proof replaced that one.
	proved: bool,
	connected: bool,
	/// A request for the address was signed for it, which matters only to a fault.
	signed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Held {
	Nobody,
	Signed(usize),
	Proved(Proven, Option<Proven>),
}

/// A session the address proved, and how many times [`CONSENT`] passed since.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Proven {
	by: usize,
	age: u32,
}

impl Proven {
	/// Whether a proof given now by session `i` outranks this one.
	fn yields(self, i: usize) -> bool {
		self.by < i || self.age > 0
	}
}

impl Held {
	fn holder(self) -> Option<usize> {
		match self {
			Self::Nobody => None,
			Self::Signed(holder) => Some(holder),
			Self::Proved(holder, _) => Some(holder.by),
		}
	}

	fn next(self) -> Option<usize> {
		match self {
			Self::Proved(_, next) => next.map(|next| next.by),
			_ => None,
		}
	}

	/// Read `hold` back with `index` numbering its sessions. An age counts only up to what still
	/// decides anything: whether the holder's is stale, and was when the next one's was given.
	fn read(hold: Option<&Hold>, index: impl Fn(&Arc<Entry>) -> usize) -> Self {
		let age = |proof: &Proof| (NOW.saturating_duration_since(proof.at).as_secs() / CONSENT.as_secs()) as u32;
		match hold {
			None => Self::Nobody,
			Some(Hold::Signed(holder)) => Self::Signed(index(holder)),
			Some(Hold::Proved { holder, next }) => {
				let next = next.as_ref().map(|next| Proven {
					by: index(&next.entry),
					age: age(next).min(1),
				});
				let holder = Proven {
					by: index(&holder.entry),
					age: age(holder).min(1 + next.map_or(0, |next| next.age)),
				};
				Self::Proved(holder, next)
			}
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
	/// In the order they registered.
	sessions: Vec<Sess>,
	held: Held,
	fault: Fault,
}

#[derive(Clone, Copy, Debug)]
enum Step {
	Register,
	Close(usize),
	Drop(usize),
	Request(usize, Signature),
	/// Requests from as many other addresses as the session may keep.
	Rotate(usize),
	/// As many other addresses prove the session's peer.
	Move(usize),
	/// [`CONSENT`] passes.
	Age,
	Check(usize),
	/// As many checks to other addresses as the session may keep.
	Fill(usize),
	/// An answer to a session's check, sent or not, from the address or another one.
	Answer(usize, Reply, u16),
	Connect(usize),
	Dtls,
	Media,
}

#[derive(Clone, Copy, Debug)]
enum Signature {
	Valid,
	Wrong,
	Missing,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Reply {
	Success,
	/// As FFmpeg answers.
	Unmapped,
	/// The peer at the address answers a check meant for another peer.
	Stranger,
	UnmappedStranger,
	Conflict,
}

impl Reply {
	fn proves(self) -> bool {
		matches!(self, Self::Success | Self::Unmapped)
	}
}

#[derive(Debug, PartialEq)]
enum Observation {
	/// Whom a datagram reached, and whether it counted as signed.
	Reached([Option<usize>; 2], bool),
	Violation(&'static str),
}

fn index(entry: &Arc<Entry>) -> usize {
	NAMES.iter().position(|name| *name == entry.ufrag).unwrap()
}

impl State {
	fn new(fault: Fault) -> Self {
		Self {
			sessions: Vec::new(),
			held: Held::Nobody,
			fault,
		}
	}

	/// Whom the address belongs to, leaving out sessions that ended.
	fn live(&self) -> Held {
		let open = |i: &usize| self.sessions[*i].open;
		match self.held {
			Held::Signed(holder) if open(&holder) => self.held,
			Held::Proved(holder, next) => {
				let open = |proven: &Proven| open(&proven.by);
				let next = next.filter(open);
				match (Some(holder).filter(open), next) {
					(Some(holder), Some(next)) => Held::Proved(holder, Some(next)),
					// Alone, only whether its proof is stale matters.
					(Some(only), None) | (None, Some(only)) => Held::Proved(
						Proven {
							age: only.age.min(1),
							..only
						},
						None,
					),
					(None, None) => Held::Nobody,
				}
			}
			_ => Held::Nobody,
		}
	}

	// Rebuild channels instead of sharing mutable inboxes between klaw branches.
	fn registry(&self) -> (Registry, Vec<mpsc::Receiver<Packet>>) {
		let mut r = Registry::new();
		let mut receivers = Vec::new();
		for (i, session) in self.sessions.iter().enumerate() {
			let (tx, rx) = mpsc::channel(1);
			if session.open {
				receivers.push(rx);
			}
			r.register(&creds(i), Some(PASSWORDS[i].into()), None, tx);
			let registered = r.by_ufrag.get_mut(NAMES[i]).unwrap();
			let order = registered.entry.order;
			if session.listed {
				registered.addrs.push_back(contested());
			}
			if session.connected {
				r.remove_pending(order);
			}
			if session.checked {
				r.check(NAMES[i], (id(i), contested()));
			}
		}
		let entry = |i: usize| r.by_ufrag[NAMES[i]].entry.clone();
		let hold = match self.held {
			Held::Nobody => None,
			Held::Signed(holder) => Some(Hold::Signed(entry(holder))),
			Held::Proved(holder, next) => {
				let proven = |proven: Proven| proof(entry(proven.by), proven.age);
				Some(Hold::Proved {
					holder: proven(holder),
					next: next.map(proven),
				})
			}
		};
		if let Some(hold) = hold {
			r.by_addr.insert(contested(), hold);
		}
		(r, receivers)
	}

	/// Read the table back, checking that its indexes agree and stay bounded.
	fn observe(&mut self, r: &Registry, out: &mut Vec<Observation>) {
		let mut check = |holds: bool| {
			if !holds {
				out.push(Observation::Violation("TableConsistency"));
			}
		};
		check(r.by_ufrag.len() == self.sessions.len());
		for (src, hold) in &r.by_addr {
			for entry in hold.entries() {
				check(
					r.by_ufrag
						.get(&entry.ufrag)
						.is_some_and(|s| Arc::ptr_eq(&s.entry, entry) && s.addrs.contains(src)),
				);
			}
			check(match hold {
				Hold::Proved {
					holder,
					next: Some(next),
				} => next.outranks(holder) && !Arc::ptr_eq(&next.entry, &holder.entry),
				_ => true,
			});
		}
		for (sent, entry) in &r.checks {
			check(r.by_ufrag.get(&entry.ufrag).is_some_and(|s| s.checks.contains(sent)));
		}
		for (i, session) in self.sessions.iter_mut().enumerate() {
			let Some(s) = r.by_ufrag.get(NAMES[i]) else {
				check(false);
				continue;
			};
			check(s.addrs.len() <= MAX_ADDRS && s.checks.len() <= CHECKS);
			check((s.addrs.iter()).all(|src| r.by_addr.get(src).is_some_and(|hold| hold.names(&s.entry))));
			check((s.addrs.iter().enumerate()).all(|(n, src)| !s.addrs.range(..n).any(|other| other == src)));
			check((s.checks.iter()).all(|sent| r.checks.get(sent).is_some_and(|entry| Arc::ptr_eq(entry, &s.entry))));
			session.listed = s.addrs.contains(&contested());
			session.checked = s.checks.contains(&(id(i), contested()));
			check(session.sent || !session.checked);
		}
		self.held = Held::read(r.by_addr.get(&contested()), index);
	}

	/// The address answered `i`. That renews a holder's proof. Another session takes the address from
	/// a holder that yields to it, or waits for its ICE to, unless a newer one waits already.
	fn prove(&mut self, i: usize) {
		if let Held::Proved(holder, next) = self.live() {
			let connected = self.sessions[i].connected;
			if holder.by == i {
				// An older one waits only on a stale proof.
				self.sessions[..i].iter_mut().for_each(|older| older.proved = false);
			} else if !holder.yields(i) || !connected && next.is_some_and(|next| next.by > i) {
				return;
			} else if connected {
				self.take(i);
			} else if let Some(next) = next {
				self.sessions[next.by].proved = false;
			}
		}
		self.sessions[i].proved = true;
	}

	/// The address moves to `i`, which ends the proof of its holder and of every older session.
	fn take(&mut self, i: usize) {
		let holder = self.live().holder();
		for (other, session) in self.sessions.iter_mut().enumerate() {
			session.proved &= other >= i && holder != Some(other);
		}
	}

	/// Take `event`, recording what it does on `out`.
	fn apply(&mut self, event: Step, out: &mut Vec<Observation>) {
		let (mut r, mut receivers) = self.registry();
		let mut reached = |(targets, signed): ([Option<Arc<Entry>>; 2], bool)| {
			out.push(Observation::Reached(
				targets.each_ref().map(|target| target.as_ref().map(index)),
				signed,
			));
		};
		let mut dropped = None;
		match event {
			Step::Register => {
				let i = self.sessions.len();
				let (tx, rx) = mpsc::channel(1);
				receivers.push(rx);
				r.register(&creds(i), Some(PASSWORDS[i].into()), None, tx);
				self.sessions.push(Sess {
					open: true,
					checked: false,
					listed: false,
					sent: false,
					proved: false,
					connected: false,
					signed: false,
				});
			}
			// Closing drops the receiver, which the next step's table does.
			Step::Close(i) => {
				let session = &mut self.sessions[i];
				(session.open, session.proved, session.connected, session.signed) = (false, false, false, false);
			}
			Step::Drop(i) => {
				let holder = self.live().holder();
				let registry = Arc::new(Mutex::new(r));
				drop(Registration {
					ufrag: NAMES[i].into(),
					registry: registry.clone(),
				});
				r = Arc::into_inner(registry).unwrap().into_inner().unwrap();
				dropped = Some(i);
				if self.fault == Fault::RequestInherits
					&& holder == Some(i)
					&& let Some(heir) = self.sessions.iter().position(|s| s.open && s.signed)
					&& heir != i
				{
					let entry = r.by_ufrag[NAMES[heir]].entry.clone();
					r.by_addr.insert(contested(), Hold::Signed(entry.clone()));
					r.touch(&entry, contested());
				}
			}
			Step::Request(i, signature) => {
				let data = &REQUESTS[i][signature as usize];
				reached(r.route(contested(), &Datagram::parse(data), *NOW));
				if matches!(signature, Signature::Valid) {
					self.sessions[i].signed = self.fault == Fault::RequestInherits;
					if self.fault == Fault::RequestProves {
						let entry = r.by_ufrag[NAMES[i]].entry.clone();
						r.prove(proof(entry, 0), contested());
					}
				}
			}
			// Only the contested address can affect another session, so the table read back
			// leaves the others out.
			Step::Rotate(i) => {
				let entry = r.by_ufrag[NAMES[i]].entry.clone();
				for port in 3..3 + MAX_ADDRS as u16 {
					r.by_addr.insert(addr(port), Hold::Signed(entry.clone()));
					r.touch(&entry, addr(port));
				}
				if self.fault == Fault::RequestsEvict {
					r.release(&entry, contested());
					r.forget(NAMES[i], contested());
				}
			}
			Step::Move(i) => {
				let entry = r.by_ufrag[NAMES[i]].entry.clone();
				for port in 3..3 + MAX_ADDRS as u16 {
					r.prove(proof(entry.clone(), 0), addr(port));
				}
				self.sessions[i].proved = false;
			}
			Step::Age => {
				if let Some(Hold::Proved { holder, next }) = r.by_addr.get_mut(&contested()) {
					for proof in std::iter::once(holder).chain(next) {
						proof.at = proof.at.checked_sub(CONSENT).unwrap();
					}
				}
			}
			Step::Check(i) => {
				r.check(NAMES[i], (id(i), contested()));
				self.sessions[i].sent = true;
			}
			Step::Fill(i) => {
				for port in 3..3 + CHECKS as u16 {
					r.check(NAMES[i], (id(i), addr(port)));
				}
				self.sessions[i].sent = false;
			}
			Step::Answer(i, reply, port) => {
				static ANSWERS: LazyLock<[[Vec<u8>; 5]; 3]> = LazyLock::new(|| {
					std::array::from_fn(|i| {
						let mapped = StunMessage::binding_reply(id(i), contested());
						[
							encode(mapped, Some(PASSWORDS[i].as_bytes())),
							crate::ice::ffmpeg_reply(id(i), PASSWORDS[i]),
							encode(mapped, Some(b"stranger")),
							crate::ice::ffmpeg_reply(id(i), "stranger"),
							encode(
								StunMessage::binding_role_conflict_reply(id(i)),
								Some(PASSWORDS[i].as_bytes()),
							),
						]
					})
				});
				let data = &ANSWERS[i][reply as usize];
				if self.fault == Fault::ProofsLast
					&& reply.proves()
					&& self.sessions[i].sent
					&& port == 1 && let Some(Hold::Proved { holder, .. }) = r.by_addr.get_mut(&contested())
				{
					holder.at = *NOW;
				}
				if self.fault == Fault::ProofConnects {
					let order = r.by_ufrag[NAMES[i]].entry.order;
					r.remove_pending(order);
				}
				reached(r.route(addr(port), &Datagram::parse(data), *NOW));
				let entry = r.by_ufrag[NAMES[i]].entry.clone();
				if self.sessions[i].sent && port == 1 {
					if self.fault == Fault::AnyAnswerSettles {
						r.settle(&entry, (id(i), contested()));
					}
					if reply.proves() {
						self.sessions[i].sent = false;
						if self.sessions[i].open {
							self.prove(i);
						}
					} else if self.fault == Fault::AnyoneProves && reply != Reply::Conflict {
						r.prove(proof(entry, 0), contested());
					}
				}
			}
			Step::Connect(i) => {
				r.connect(NAMES[i]);
				self.sessions[i].connected = true;
				if self.live().next() == Some(i) {
					self.take(i);
				}
			}
			Step::Dtls => reached(r.route(contested(), &Datagram::Dtls, *NOW)),
			Step::Media => reached(r.route(contested(), &Datagram::Other, *NOW)),
		}
		if let Some(i) = dropped {
			// The rest move up, keeping their order.
			let mut rest = Self::new(self.fault);
			self.observe_dropped(&r, i, &mut rest, out);
			*self = rest;
		} else {
			self.observe(&r, out);
		}
	}

	/// Read the table back without session `i`, whose registration dropped.
	fn observe_dropped(&self, r: &Registry, i: usize, rest: &mut Self, out: &mut Vec<Observation>) {
		if r.by_ufrag.contains_key(NAMES[i])
			|| r.by_addr
				.values()
				.flat_map(Hold::entries)
				.any(|entry| index(entry) == i)
			|| r.checks.values().any(|entry| index(entry) == i)
		{
			out.push(Observation::Violation("DropLeavesNothing"));
		}
		let up = |j: usize| if j > i { j - 1 } else { j };
		rest.sessions = self.sessions.clone();
		rest.sessions.remove(i);
		rest.held = Held::read(r.by_addr.get(&contested()), |entry| up(index(entry)));
		for (j, session) in self.sessions.iter().enumerate().filter(|(j, _)| *j != i) {
			let s = &r.by_ufrag[NAMES[j]];
			let listed = s.addrs.contains(&contested());
			let named = (r.by_addr.get(&contested())).is_some_and(|hold| hold.names(&s.entry));
			if listed != named || s.checks.contains(&(id(j), contested())) != session.checked {
				out.push(Observation::Violation("TableConsistency"));
			}
			rest.sessions[up(j)].listed = listed;
		}
	}

	/// Whether `event` may lead to `next`, observed as `out`.
	fn judge(&self, event: &Step, next: &Self, out: &[Observation]) -> std::result::Result<(), &'static str> {
		for observation in out {
			if let Observation::Violation(rule) = observation {
				return Err(rule);
			}
		}
		// A dropped session's successors move up.
		let up = |j: usize| match event {
			Step::Drop(i) if j == *i => None,
			Step::Drop(i) if j > *i => Some(j - 1),
			_ => Some(j),
		};
		let (before, after) = (self.live(), next.live());
		let kept = before.holder().and_then(up).filter(|i| next.sessions[*i].open);

		match event {
			// Datagrams go to the holder, and DTLS to the session that takes over next.
			Step::Dtls | Step::Media => {
				let next = before.next().filter(|_| matches!(event, Step::Dtls));
				let expected = [before.holder(), next];
				if *out != [Observation::Reached(expected, false)] {
					return Err("Delivery");
				}
				// A session the address did not prove gets nothing while one it did is there.
				let proved = |i: &usize| self.sessions[*i].proved;
				let live = (0..self.sessions.len()).filter(|i| self.sessions[*i].open);
				if live.clone().any(|i| proved(&i)) && !expected.iter().flatten().all(proved) {
					return Err("NoCopyWithoutProof");
				}
			}
			// An answer goes to the session that sent the check there, and to nobody else.
			Step::Answer(i, reply, port) => {
				let expected = (self.sessions[*i].sent && *port == 1).then_some(*i);
				if *out
					!= [Observation::Reached(
						[expected, None],
						expected.is_some() && reply.proves(),
					)] {
					return Err("AnswerReachesItsCheck");
				}
				if expected.is_none() || !reply.proves() {
					if after != before {
						return Err("NoTakeoverWithoutProof");
					}
				} else if self.sessions[*i].open {
					// A proof takes the address at once from nobody, from a session without one, and
					// for a connected session from an older one. Or it waits for ICE.
					let taken = match before {
						Held::Nobody | Held::Signed(_) => true,
						Held::Proved(holder, _) => {
							holder.by == *i || (self.sessions[*i].connected && holder.yields(*i))
						}
					};
					if !taken && after.holder() == Some(*i) {
						return Err("NoTakeoverBeforeIce");
					}
					let waits = matches!(before, Held::Proved(holder, _) if holder.yields(*i));
					if taken && after.holder() != Some(*i)
						|| !taken && waits && after.next().is_none_or(|next| next < *i)
					{
						return Err("ProofCounts");
					}
					if !taken && !waits && after.next() == Some(*i) {
						return Err("NoCopyWhileFresh");
					}
				}
			}
			// A request proves nothing, however many addresses it comes from.
			Step::Rotate(_) if matches!(before, Held::Proved(..)) && after != before => {
				return Err("RequestsEvictNoProof");
			}
			// Connecting takes the address, but gives no new proof.
			Step::Connect(i) if before.next() == Some(*i) => {
				if !matches!((before, after), (Held::Proved(_, Some(next)), Held::Proved(holder, _)) if next == holder)
				{
					return Err("ProofCounts");
				}
			}
			// A request without a valid signature, or for an address a session holds, changes nothing.
			Step::Request(i, signature) => {
				let takes = before == Held::Nobody && matches!(signature, Signature::Valid) && self.sessions[*i].open;
				if after != if takes { Held::Signed(*i) } else { before } {
					return Err("NoTakeoverWithoutProof");
				}
			}
			_ => {}
		}
		match after.holder() {
			// Only a proof moves an address nobody asked for, and only the one of a connected session
			// that is newer, or comes after the holder's went stale, moves one that its holder proved.
			Some(holder) if Some(holder) != kept && !matches!(event, Step::Request(..)) => {
				let session = &next.sessions[holder];
				if !session.proved {
					return Err("NoTakeoverWithoutProof");
				}
				if matches!(before, Held::Proved(..))
					&& kept.is_some_and(|kept| {
						let stale = matches!(before, Held::Proved(holder, _) if holder.age > 0);
						kept > holder && !stale || !session.connected
					}) && !matches!(event, Step::Move(_))
				{
					return Err("NoTakeoverBeforeIce");
				}
			}
			// Only its holder gives an address up.
			None if kept.is_some()
				&& !matches!(event, Step::Rotate(i) | Step::Move(i) if before.holder() == Some(*i)) =>
			{
				return Err("NothingLost");
			}
			_ => {}
		}
		Ok(())
	}
}

impl Machine for State {
	type Event = Step;

	fn step(&self, event: Step, cx: &mut klaw::Step<'_, Self>) -> std::result::Result<(), Disabled> {
		let mut observed = Vec::new();
		let next = cx.mutate();
		next.apply(event, &mut observed);
		let judged = self.judge(&event, next, &observed);
		cx.rule(judged);
		for observation in observed {
			cx.emit(|| observation);
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Step>) {
		out.extend([Step::Dtls, Step::Media, Step::Age]);
		if self.sessions.len() < NAMES.len() {
			out.push(Step::Register);
		}
		for (i, session) in self.sessions.iter().enumerate() {
			out.push(Step::Drop(i));
			for signature in [Signature::Valid, Signature::Wrong, Signature::Missing] {
				out.push(Step::Request(i, signature));
			}
			for reply in [
				Reply::Success,
				Reply::Unmapped,
				Reply::Stranger,
				Reply::UnmappedStranger,
				Reply::Conflict,
			] {
				out.push(Step::Answer(i, reply, 1));
			}
			out.push(Step::Answer(i, Reply::Success, 2));
			if session.listed {
				out.push(Step::Rotate(i));
				out.push(Step::Move(i));
			}
			// Only an agent that reads its inbox checks or connects.
			if session.open {
				out.push(Step::Close(i));
				if session.sent {
					out.push(Step::Fill(i));
				} else {
					out.push(Step::Check(i));
				}
				if !session.connected {
					out.push(Step::Connect(i));
				}
			}
		}
	}
}

/// The rules cover the states that matter only if the search gets there.
#[test]
fn routing() {
	let fresh = |by| Proven { by, age: 0 };
	klaw::checker(State::new(Fault::None))
		// `.config/nextest.toml` reserves as many threads.
		.threads(NonZeroUsize::new(4).unwrap())
		// A peer proved its new session while its old one holds the address and a third has asked.
		.cover("proved behind a holder", |s| {
			s.held == Held::Proved(fresh(0), Some(fresh(2))) && s.sessions[1].connected && !s.sessions[1].proved
		})
		// The newer session took it.
		.cover("taken by the newer session", |s| {
			s.held == Held::Proved(fresh(1), None) && s.sessions[0].open && s.sessions[0].connected
		})
		// A session without proof holds it beside one that proves itself next.
		.cover("held without proof", |s| {
			s.held == Held::Signed(1) && s.sessions[0].open && s.sessions[0].sent
		})
		// An older session waits for its ICE to take it from one that stopped answering.
		.cover("next behind a silent holder", |s| {
			s.held == Held::Proved(Proven { by: 1, age: 1 }, Some(fresh(0))) && s.sessions[1].connected
		})
		// And its proof grows old meanwhile, but does not lose its lead.
		.cover("next with an aging proof", |s| {
			s.held == Held::Proved(Proven { by: 1, age: 2 }, Some(Proven { by: 0, age: 1 }))
		})
		.check()
		.unwrap();
}

#[test]
fn guards_matter() {
	for (fault, rule) in [
		(Fault::RequestProves, "NoTakeoverWithoutProof"),
		(Fault::AnyoneProves, "NoTakeoverWithoutProof"),
		(Fault::ProofConnects, "NoTakeoverBeforeIce"),
		(Fault::RequestInherits, "NoTakeoverWithoutProof"),
		(Fault::AnyAnswerSettles, "AnswerReachesItsCheck"),
		(Fault::RequestsEvict, "RequestsEvictNoProof"),
		(Fault::ProofsLast, "ProofCounts"),
	] {
		let Err(klaw::Error::Violation(v)) = klaw::checker(State::new(fault)).check() else {
			panic!("missed {fault:?}");
		};
		assert_eq!(v.rule, rule, "{fault:?}");
	}
}

#[test]
fn mapped_peer_reuses_reply_source() {
	let mut route = Route {
		paths: VecDeque::new(),
		ufrag: NAMES[0].into(),
		registry: Arc::new(Mutex::new(Registry::new())),
	};
	let peer = addr(1);
	let mapped = SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(), 1);
	let local = addr(2);
	route.learn(peer, local, local.ip(), false);
	assert_eq!(route.source(mapped, local), Some(local.ip()));
	route.learn(mapped, local, local.ip(), false);
	assert_eq!(route.paths.len(), 1);
}

fn route() -> Route {
	Route {
		paths: VecDeque::new(),
		ufrag: NAMES[0].into(),
		registry: Arc::new(Mutex::new(Registry::new())),
	}
}

/// A peer whose NAT remaps its address 20 times keeps the IP its newest address reaches us at, so
/// our checks and replies to it leave from there, even once every older path is proved.
#[test]
fn a_moving_peer_keeps_its_newest_path() {
	let mut route = route();
	let candidate = addr(443);
	for i in 1..=20u8 {
		let peer = SocketAddr::from(([198, 51, 100, i], 5000));
		let ip = IpAddr::from([10, 0, 0, i]);
		// A move's first datagram is a binding request, which proves nothing yet.
		route.learn(peer, candidate, ip, false);
		assert_eq!(
			route.source(peer, candidate),
			Some(ip),
			"move {i} request lost its path"
		);
		// Then the peer's answer to our check proves it.
		route.learn(peer, candidate, ip, true);
		assert_eq!(route.source(peer, candidate), Some(ip), "move {i} answer lost its path");
	}
}

/// A request teaches a path until an answer proves one. After that only another answer changes it,
/// and requests from elsewhere push out one another, not it.
#[test]
fn a_request_changes_no_proved_path() {
	let mut route = route();
	let candidate = addr(443);
	let peer = |id: u8| SocketAddr::from(([198, 51, 100, id], 5000));
	let ip = |id: u8| IpAddr::from([10, 0, 0, id]);
	for (learned, proved, expected) in [(1, false, 1), (2, false, 2), (3, true, 3), (4, false, 3), (5, true, 5)] {
		route.learn(peer(0), candidate, ip(learned), proved);
		assert_eq!(route.source(peer(0), candidate), Some(ip(expected)));
	}
	for id in 1..=2 * MAX_ADDRS as u8 {
		route.learn(peer(id), candidate, ip(id), false);
		assert_eq!(route.source(peer(id), candidate), Some(ip(id)));
		assert_eq!(route.source(peer(0), candidate), Some(ip(5)));
	}
	assert_eq!(route.paths.len(), MAX_ADDRS);
}
