//! Project the shared socket onto one contested address. Three registrations
//! suffice for a holder, a claimant and a replacement. Only A needs a concrete
//! check history: any session can play A. Its other path can answer checks
//! independently. ICE can connect at any step, even on an unrelated role switch.
//! The one-slot ring forces eviction. The production capacities are exercised
//! separately, including a burst of unrelated addresses evicting this one.

use std::sync::LazyLock;

use klaw::{Disabled, Explore, Machine};
use str0m::ice::TransId;

use super::*;
use crate::ice::Driver;
use kio::clock::Instant;
use str0m::IceConnectionState;

const A: usize = 0;
const NAMES: [&str; 3] = ["one", "two", "three"];

fn addr(port: u16) -> SocketAddr {
	([127, 0, 0, 1], port).into()
}

/// A session's route over `registry`, sending on a socket the model never uses.
fn route(ufrag: &str, registry: Registry) -> Route {
	static STATE: LazyLock<Arc<UdpSocketState>> = LazyLock::new(|| {
		let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		Arc::new(UdpSocketState::new((&socket).into()).unwrap())
	});
	Route {
		state: STATE.clone(),
		paths: VecDeque::new(),
		ufrag: ufrag.into(),
		registry: Arc::new(Mutex::new(registry)),
	}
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

// A fixed STUN indication supplies a deterministic transaction ID.
fn id(n: u8) -> TransId {
	let mut msg = [n; 20];
	msg[..8].copy_from_slice(&[0, 0x11, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
	StunMessage::parse(&msg).unwrap().trans_id()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Inbox {
	Absent,
	Open,
	Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Fault {
	None,
	ConfirmOnRequest,
	SkipCheck,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Gate {
	driver: Driver<(), 1>,
	// Independent evidence from send and response events, never the ring under test.
	sent: Option<(u8, u16)>,
	proved: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
	inboxes: [Inbox; 3],
	listed: [bool; 3],
	holder: Option<usize>,
	claim: Option<usize>,
	gate: Option<Gate>,
	fault: Fault,
}

#[derive(Clone, Copy, Debug)]
enum Step {
	Register(usize),
	Close(usize),
	Drop(usize),
	Request(usize, Signature),
	Rotate(usize),
	Media,
	Check(u8, u16),
	Answer(u8, u16, Reply),
	Connect,
}

#[derive(Clone, Copy, Debug)]
enum Signature {
	Valid,
	Wrong,
	Missing,
}

#[derive(Clone, Copy, Debug)]
enum Reply {
	Success,
	Conflict,
	Full,
}

#[derive(Debug)]
enum Observation {
	Confirm(SocketAddr),
	Media(Option<usize>),
	Violation(&'static str),
}

fn owner(entry: &Arc<Entry>) -> usize {
	NAMES.iter().position(|name| *name == entry.ufrag).unwrap()
}

impl State {
	fn new(fault: Fault) -> Self {
		Self {
			inboxes: [Inbox::Absent; 3],
			listed: [false; 3],
			holder: None,
			claim: None,
			gate: None,
			fault,
		}
	}

	// Rebuild channels instead of sharing mutable inboxes between klaw branches.
	// Keep the reverse index even for closed sessions. A later Registration
	// drop may see stale entries after lazy promotion to a new holder.
	fn registry(&self) -> (Registry, Vec<mpsc::Receiver<Packet>>) {
		let mut r = Registry {
			hmac: rind_str0m::default_provider().sha1_hmac_provider,
			by_ufrag: HashMap::new(),
			by_addr: HashMap::new(),
			claims: HashMap::new(),
		};
		let mut receivers = Vec::new();
		for (i, inbox) in self.inboxes.iter().enumerate() {
			if *inbox == Inbox::Absent {
				continue;
			}
			let (tx, rx) = mpsc::channel(1);
			if *inbox == Inbox::Open {
				receivers.push(rx);
			}
			r.register(&creds(i), tx);
			let session = r.by_ufrag.get_mut(NAMES[i]).unwrap();
			if self.listed[i] {
				session.addrs.push_back(addr(1));
			}
			if self.holder == Some(i) || self.claim == Some(i) {
				let map = if self.holder == Some(i) {
					&mut r.by_addr
				} else {
					&mut r.claims
				};
				map.insert(addr(1), session.entry.clone());
			}
		}
		(r, receivers)
	}

	fn observe(&mut self, r: &Registry, out: &mut Vec<Observation>) {
		for (src, entry) in r.by_addr.iter().chain(&r.claims) {
			if !r
				.by_ufrag
				.get(&entry.ufrag)
				.is_some_and(|s| Arc::ptr_eq(&s.entry, entry) && s.addrs.contains(src))
			{
				out.push(Observation::Violation("TableConsistency"));
			}
		}
		for (i, name) in NAMES.iter().enumerate() {
			let Some(session) = r.by_ufrag.get(*name) else {
				self.listed[i] = false;
				if self.inboxes[i] != Inbox::Absent {
					out.push(Observation::Violation("TableConsistency"));
				}
				continue;
			};
			self.listed[i] = session.addrs.contains(&addr(1));
			if self.inboxes[i] == Inbox::Absent
				|| session.addrs.iter().filter(|src| **src == addr(1)).count() > 1
				|| session.addrs.iter().any(|src| {
					!session.entry.sender.is_closed()
						&& ![&r.by_addr, &r.claims]
							.iter()
							.any(|map| map.get(src).is_some_and(|e| Arc::ptr_eq(e, &session.entry)))
				}) {
				out.push(Observation::Violation("TableConsistency"));
			}
			if session.addrs.len() > MAX_ADDRS {
				out.push(Observation::Violation("BoundedPerSessionAddrs"));
			}
		}
		self.holder = r.by_addr.get(&addr(1)).map(owner);
		self.claim = r.claims.get(&addr(1)).map(owner);
		if self.holder.is_some() && self.holder == self.claim {
			out.push(Observation::Violation("TableConsistency"));
		}
	}
}

impl Machine for State {
	type Event = Step;
	type Output = Observation;

	fn step(&mut self, event: Step, out: &mut Vec<Observation>) -> std::result::Result<(), Disabled> {
		let src = addr(1);
		let (mut r, mut receivers) = self.registry();
		match event {
			Step::Register(i) => {
				let (tx, rx) = mpsc::channel(1);
				receivers.push(rx);
				r.register(&creds(i), tx);
				self.inboxes[i] = Inbox::Open;
				if i == A {
					self.gate = Some(Gate {
						driver: Driver::new(Instant::ZERO, true),
						sent: None,
						proved: None,
					});
				}
			}
			Step::Close(i) => {
				self.inboxes[i] = Inbox::Closed;
				if i == A {
					self.gate = None;
				}
			}
			Step::Drop(i) => {
				let registry = Arc::new(Mutex::new(r));
				drop(Registration {
					ufrag: NAMES[i].into(),
					registry: registry.clone(),
				});
				r = Arc::into_inner(registry).unwrap().into_inner().unwrap();
				self.inboxes[i] = Inbox::Absent;
				if i == A {
					self.gate = None;
				}
			}
			Step::Request(i, signature) => {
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
				let data = &REQUESTS[i][signature as usize];
				r.route(src, &Datagram::parse(data));
				if self.fault == Fault::ConfirmOnRequest && matches!(signature, Signature::Valid) {
					let route = route(NAMES[i], r);
					route.confirm(src);
					r = Arc::into_inner(route.registry).unwrap().into_inner().unwrap();
				}
			}
			Step::Rotate(i) => {
				// Fill with fresh, uncontested addresses. Only the contested key
				// can affect another session, so project the rest away afterwards.
				let entry = r.by_ufrag[NAMES[i]].entry.clone();
				for port in 3..3 + MAX_ADDRS as u16 {
					r.by_addr.insert(addr(port), entry.clone());
					r.touch(&entry, addr(port));
				}
			}
			Step::Media => {
				let ([first, second], _) = r.route(src, &Datagram::Other);
				out.push(Observation::Media(first.as_ref().map(owner)));
				if second.is_some() {
					out.push(Observation::Violation("NoUnconfirmedHijack"));
				}
			}
			Step::Answer(n, port, reply) => {
				let src = addr(port);
				if port == 2 {
					let entry = r.by_ufrag[NAMES[A]].entry.clone();
					r.by_addr.insert(src, entry.clone());
					r.touch(&entry, src);
				}
				let msg = match reply {
					Reply::Success | Reply::Full => StunMessage::binding_reply(id(n), src),
					Reply::Conflict => StunMessage::binding_role_conflict_reply(id(n)),
				};
				let data = encode(msg, Some(b"peer"));
				let (targets, _) = r.route(src, &Datagram::parse(&data));
				if port == 1
					&& let (Some(holder), Some(claim)) = (self.holder, self.claim)
					&& self.inboxes[holder] == Inbox::Open
					&& self.inboxes[claim] == Inbox::Open
					&& targets.each_ref().map(|target| target.as_ref().map(owner)) != [Some(holder), Some(claim)]
				{
					out.push(Observation::Violation("AnswerFanout"));
				}
				for target in targets.into_iter().flatten() {
					if owner(&target) != A {
						continue;
					}
					if matches!(reply, Reply::Full) {
						target.sender.try_send(Packet::new(Vec::new(), src)).unwrap();
					}
					let delivered = target.sender.try_send(Packet::new(data.clone(), src)).is_ok();
					if delivered {
						let gate = self.gate.as_mut().unwrap();
						gate.driver.receive(&StunMessage::parse(&data).unwrap(), src);
						if matches!(reply, Reply::Success) && gate.sent == Some((n, port)) {
							gate.proved.get_or_insert(port);
						}
					}
				}
			}
			Step::Connect => {
				let route = route(NAMES[A], r);
				let mut gate = self.gate.take().unwrap();
				let mut confirmed = gate.driver.ice(IceConnectionState::Connected);
				if self.fault == Fault::SkipCheck {
					confirmed.push(src);
				}
				for address in confirmed {
					out.push(Observation::Confirm(address));
					route.confirm(address);
				}
				r = Arc::into_inner(route.registry).unwrap().into_inner().unwrap();
			}
			Step::Check(n, port) => {
				let gate = self.gate.as_mut().unwrap();
				let request = StunMessage::binding_request("peer:one", id(n), true, 0, 1, false);
				let data = encode(request, Some(b"peer"));
				gate.driver
					.transmit(&data, addr(port), None, std::task::Poll::Ready(Ok(())));
				gate.sent = Some((n, port));
			}
		}
		self.observe(&r, out);
		Ok(())
	}
}

impl Explore for State {
	fn events(&self, out: &mut Vec<Step>) {
		out.push(Step::Media);
		for (i, inbox) in self.inboxes.iter().enumerate() {
			match inbox {
				Inbox::Absent => out.push(Step::Register(i)),
				Inbox::Open => out.push(Step::Close(i)),
				Inbox::Closed => {}
			}
			if *inbox != Inbox::Absent {
				out.push(Step::Drop(i));
				if self.holder == Some(i) || self.claim == Some(i) {
					out.push(Step::Rotate(i));
				}
			}
			for sig in [Signature::Valid, Signature::Wrong, Signature::Missing] {
				out.push(Step::Request(i, sig));
			}
		}
		if self.gate.is_some() {
			out.push(Step::Connect);
			for port in 1..=2 {
				for n in 0..=1 {
					out.push(Step::Check(n, port));
					for reply in [Reply::Success, Reply::Conflict, Reply::Full] {
						out.push(Step::Answer(n, port, reply));
					}
				}
			}
		}
	}

	fn transition(&self, event: &Step, next: &Self, out: &[Observation]) -> std::result::Result<(), &'static str> {
		let proved = self.gate.as_ref().and_then(|g| g.proved);
		for obs in out {
			match obs {
				Observation::Violation(rule) => return Err(rule),
				Observation::Confirm(src) if Some(*src) != proved.map(addr) => return Err("ConfirmRequiresValidCheck"),
				_ => {}
			}
		}
		if matches!(event, Step::Media) {
			let live = |i: &usize| self.inboxes[*i] == Inbox::Open;
			let expected = self.holder.filter(live).or(self.claim.filter(live));
			if !matches!(out, [Observation::Media(actual)] if *actual == expected) {
				return Err("NoUnconfirmedHijack");
			}
		}
		if let Step::Request(i, Signature::Wrong | Signature::Missing) = event
			&& (next.holder == Some(*i) || next.claim == Some(*i))
			&& self.holder != Some(*i)
			&& self.claim != Some(*i)
		{
			return Err("UnsignedClaim");
		}
		if let Some(holder) = self.holder
			&& self.inboxes[holder] == Inbox::Open
			&& !matches!(event, Step::Drop(i) | Step::Rotate(i) if *i == holder)
		{
			let confirmed = matches!(event, Step::Connect) && self.claim == Some(A) && proved == Some(1);
			let expected = if confirmed { Some(A) } else { self.holder };
			if next.holder != expected {
				return Err("NoUnconfirmedHijack");
			}
			if let Step::Request(i, Signature::Valid) = event
				&& self.inboxes[*i] == Inbox::Open
				&& *i != holder
				&& next.claim != Some(*i)
			{
				return Err("SignedClaim");
			}
		}
		Ok(())
	}
}

#[test]
fn routing() {
	let initial = State::new(Fault::None);
	klaw::checker(initial.clone()).exact().check().unwrap();
	assert!(
		klaw::checker(initial)
			.find(|s, _| s.holder == Some(1)
				&& s.claim == Some(A)
				&& s.gate.as_ref().is_some_and(|g| g.proved == Some(1)))
			.unwrap()
			.is_some()
	);
}

#[test]
fn guards_matter() {
	for (fault, rule) in [
		(Fault::ConfirmOnRequest, "NoUnconfirmedHijack"),
		(Fault::SkipCheck, "ConfirmRequiresValidCheck"),
	] {
		let Err(klaw::Error::Violation(v)) = klaw::checker(State::new(fault)).check() else {
			panic!("missed {fault:?}");
		};
		assert_eq!(v.rule, rule);
	}
}

#[test]
fn mapped_peer_reuses_reply_source() {
	let (registry, _receivers) = State::new(Fault::None).registry();
	let mut route = route(NAMES[A], registry);
	let peer = addr(1);
	let mapped = SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(), 1);
	let local = addr(2);
	route.learn(peer, local, local.ip());
	assert_eq!(route.source(mapped, local), Some(local.ip()));
	route.learn(mapped, local, local.ip());
	assert_eq!(route.paths.len(), 1);
}
