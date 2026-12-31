//! Tunnels between the ends of a small network, against what each should see.

use bytes::Bytes;

use super::*;
use crate::stream::{Acceptor, Answer, Error, Incoming, Port, RecvStream, SendStream};

/// Clients `0` to `2`, then the relays: the first serves two clients, the second one.
const RELAYS: [usize; 2] = [3, 4];
/// Each link's ends, whichever dials first.
const LINKS: [[usize; 2]; 4] = [[0, 3], [1, 3], [2, 4], [3, 4]];
/// The most tunnels one input opens, and claims an end holds.
const TUNNELS: usize = 12;
const CLAIMS: usize = 4;
/// Little, so that tunnels fill.
const BUFFER: usize = 16;

/// What every relay says of whoever dials at `end`.
fn who(end: usize) -> Metadata {
	Metadata::new([("end", end.to_string())]).expect("within the limits")
}

/// The `at`th byte one side of tunnel `id` sends, so that a byte lost, moved, or mixed up shows.
fn byte(id: usize, side: usize, at: usize) -> u8 {
	(id * 89 + side * 41 + at * 7 + at / 256) as u8
}

/// One side of a tunnel, which sends and reads apart from the other.
#[derive(Default)]
struct Side {
	send: Option<SendStream>,
	recv: Option<RecvStream>,
	sent: usize,
	got: usize,
	finished: bool,
	/// It read the end of what the other sent.
	ended: bool,
}

impl Side {
	fn write(&mut self, id: usize, side: usize, len: usize) {
		let Some(send) = self.send.as_mut().filter(|_| !self.finished) else {
			return;
		};
		let bytes: Vec<u8> = (0..len).map(|at| byte(id, side, self.sent + at)).collect();
		if let Poll::Ready(Ok(wrote)) = send.poll_write_buf(&noop(), &mut Bytes::from(bytes)) {
			self.sent += wrote;
		}
	}

	/// Read up to `max` bytes. Fails once the other side reset it, and never reads what it did
	/// not send.
	fn read(&mut self, id: usize, side: usize, mut max: usize) {
		while let Some(recv) = self.recv.as_mut().filter(|_| max > 0 && !self.ended) {
			match recv.poll_read_chunk(&noop(), max) {
				Poll::Ready(Ok(Some(chunk))) => {
					for got in &chunk[..] {
						assert_eq!(*got, byte(id, 1 - side, self.got), "tunnel {id} reads what was sent");
						self.got += 1;
					}
					max -= chunk.len();
				}
				Poll::Ready(Ok(None)) => self.ended = true,
				Poll::Ready(Err(_)) => self.recv = None,
				Poll::Pending => return,
			}
		}
	}

	/// Whether nothing more can come of it.
	fn over(&mut self) -> bool {
		self.send
			.as_mut()
			.is_none_or(|send| send.poll_closed(&noop()).is_ready())
			&& (self.ended
				|| self
					.recv
					.as_mut()
					.is_none_or(|recv| recv.poll_reset(&noop()).is_ready()))
	}
}

/// How a tunnel stands, as the dialer hears.
enum Said {
	Awaited(Answer),
	Accepted,
	Refused(RefuseCode),
	Lost,
	/// The dialer hung up, and nobody had answered.
	Unheard,
}

struct Tunnel {
	from: usize,
	path: Path,
	/// Who may answer, and at which prefix, had nothing changed since the dial. `None` when
	/// something had been on its way at the time.
	reach: Option<Vec<(usize, Path)>>,
	said: Said,
	/// Someone who accepts there was handed it.
	arrived: bool,
	/// The dialer's, then the acceptor's.
	sides: [Side; 2],
	/// Who took it, or turned it away with a code.
	taken: Option<Result<usize, RefuseCode>>,
	/// Who had no room for it, so that it went on to another if there was one.
	full: Vec<usize>,
	/// Someone cut it, or something it needs was taken away.
	disturbed: bool,
}

impl Tunnel {
	/// Whether who had it last had no room, and the dialer has heard of no answer yet.
	fn moves(&self) -> bool {
		self.taken == Some(Err(RefuseCode::NO_CAPACITY)) && matches!(self.said, Said::Awaited(_))
	}
}

/// One end of a link.
struct LinkEnd {
	at: usize,
	link: Link<Session>,
	port: Port,
	/// What it lets the other end do.
	grant: Grant,
}

struct Network {
	world: World,
	switches: Vec<Switch>,
	/// `None` once closed.
	links: Vec<Option<[LinkEnd; 2]>>,
	claims: Vec<(usize, Acceptor)>,
	tunnels: Vec<Tunnel>,
	/// Tunnels that arrived: which, where, and the tunnel.
	arrived: Vec<(usize, usize, Incoming)>,
	/// Nothing that decides where a dial goes is on its way.
	quiet: bool,
	/// Tunnels dialed before the network last came to rest.
	landed: usize,
}

impl Network {
	fn new() -> Self {
		let mut world = World::new();
		let id = |at: usize| node_id(at as u64 + 1);
		let switches: Vec<Switch> = (0..5)
			.map(|at| world.switch(RELAYS.contains(&at).then(|| id(at))))
			.collect();
		let links = LINKS.map(|ends| {
			let (near, far) = memory::pair(memory::Config {
				stream_buffer: BUFFER,
				..Default::default()
			});
			let config = |at: usize| {
				let serves = RELAYS.contains(&at) && !RELAYS.contains(&ends[0]);
				// A dial names a hidden prefix as it does any other.
				let attach = Attach::new(switches[at].node().clone())
					.with_local(serves)
					.with_hidden(true);
				let config = Config::new()
					.with_grant(Grant::tunnel())
					.with_cost(1)
					.with_service(Service::Stream, attach);
				match RELAYS.contains(&at) {
					true => config.with_node(id(at)),
					false => config,
				}
			};
			let (dialer, driver) = link::connect(near, config(ends[0]), world.now).expect("a valid config");
			world.run(link_driver(driver));
			world.settle();
			let Poll::Ready(Ok(request)) = Accept::new(far).poll_request(&noop()) else {
				panic!("the dialer sent its SETUP");
			};
			let (listener, driver) = request.ok(config(ends[1]), world.now).expect("a valid config");
			world.run(link_driver(driver));
			let mut links = [dialer, listener].into_iter();
			Some([0, 1].map(|side| {
				let (at, link) = (ends[side], links.next().expect("two of them"));
				let role = match (RELAYS.contains(&at), RELAYS.contains(&ends[0])) {
					(false, _) => Role::Client,
					(true, true) => Role::Mesh,
					(true, false) => {
						let client = ends[0];
						Role::Relay(Arc::new(move |_| Some(who(client))))
					}
				};
				let limits = stream::Limits {
					tunnels: TUNNELS,
					buffer: BUFFER,
					..Default::default()
				};
				let service = link.service(Service::Stream).expect("attached above");
				let config = stream::Config::new(role).with_limits(limits);
				let (port, driver) = switches[at].attach(&service, config, world.now).expect("this switch's");
				world.run(stream_driver(driver));
				LinkEnd {
					at,
					link,
					port,
					grant: Grant::tunnel(),
				}
			}))
		});
		world.settle();
		Self {
			world,
			switches,
			links: links.into(),
			claims: Vec::new(),
			tunnels: Vec::new(),
			arrived: Vec::new(),
			quiet: true,
			landed: 0,
		}
	}

	/// What decides where a dial goes changed, for those on their way too.
	fn stir(&mut self) {
		self.quiet = false;
		(self.tunnels[self.landed..].iter_mut()).for_each(|tunnel| tunnel.reach = None);
		// It may be on its way again.
		(self.tunnels.iter_mut().filter(|tunnel| tunnel.moves())).for_each(|tunnel| tunnel.reach = None);
	}

	/// The links between `from` and `to` when every one of them is up.
	fn way(from: usize, to: usize) -> Vec<usize> {
		let relay = |at: usize| match at {
			0 | 1 => 3,
			2 => 4,
			relay => relay,
		};
		let mut way = Vec::new();
		way.extend((from < 3).then_some(from));
		way.extend((relay(from) != relay(to)).then_some(3));
		way.extend((to < 3).then_some(to));
		way
	}

	/// What the ends of `link` let whoever is at `at` do across it. `None` once it closed.
	fn granted(&self, link: usize, at: usize) -> Option<&Grant> {
		let ends = self.links[link].as_ref()?;
		ends.iter().find(|end| end.at != at).map(|end| &end.grant)
	}

	/// Whether every hop from `from` lets `path` be dialed, and be accepted at `to`.
	fn covers(&self, from: usize, to: usize, path: &Path) -> bool {
		let mut at = from;
		Self::way(from, to).into_iter().all(|link| {
			let next = LINKS[link][usize::from(LINKS[link][0] == at)];
			let dials = self
				.granted(link, at)
				.is_some_and(|grant| grant.dial.matches(path.as_str()));
			let accepts = self
				.granted(link, next)
				.is_some_and(|grant| grant.accept.matches(path.as_str()));
			at = next;
			dials && accepts
		})
	}

	/// Who may answer a dial of `path` at `from`: whoever claims the longest prefix, except that
	/// no relay sends a client's dial back to it.
	fn reach(&self, from: usize, path: &Path) -> Vec<(usize, Path)> {
		let covering = (self.claims.iter())
			.map(|(at, acceptor)| (*at, acceptor.claim().prefix.clone()))
			.filter(|(_, prefix)| path.strip_prefix(prefix).is_some());
		let depth = |prefix: &Path| prefix.parts().count();
		let longest = covering.clone().map(|(_, prefix)| depth(&prefix)).max();
		covering
			.filter(|(at, prefix)| Some(depth(prefix)) == longest && (*at != from || RELAYS.contains(at)))
			.collect()
	}

	/// Whether every link is up and lets everything through.
	fn open(&self) -> bool {
		(self.links.iter()).all(|ends| {
			(ends.iter().flatten()).all(|end| end.grant.dial == Prefixes::all() && end.grant.accept == Prefixes::all())
				&& ends.is_some()
		})
	}

	fn dial(&mut self, from: usize, path: Path) {
		if self.tunnels.len() == TUNNELS {
			return;
		}
		let id = self.tunnels.len();
		let mut dial = Dial::new(path.clone()).with_protocol(id.to_string());
		let dialed = match RELAYS.contains(&from) {
			true => {
				dial.metadata = who(from);
				match self.switches[from].poll_dial(&dial, &noop()) {
					Poll::Ready(dialed) => dialed,
					Poll::Pending => return,
				}
			}
			false => match &self.links[from] {
				Some([end, _]) => end.port.dial(dial),
				None => return,
			},
		};
		let reach = (self.quiet && self.open()).then(|| self.reach(from, &path));
		let mut sides = [Side::default(), Side::default()];
		// scan:allow(error-branch, test): fuzz oracle
		let said = match dialed {
			Ok(dialed) => {
				sides[0].send = Some(dialed.send);
				Said::Awaited(dialed.answer)
			}
			Err(Error::Refused(code)) => Said::Refused(code),
			Err(err) => panic!("a valid dial fails: {err}"),
		};
		self.tunnels.push(Tunnel {
			from,
			path,
			reach,
			said,
			arrived: false,
			sides,
			taken: None,
			full: Vec::new(),
			disturbed: false,
		});
	}

	/// Hear of what arrived and what was answered.
	fn hear(&mut self) {
		for (at, acceptor) in &self.claims {
			while let Poll::Ready(incoming) = acceptor.poll_accept(&noop()) {
				let id: usize = incoming.protocol().parse().expect("each dial names its number");
				let tunnel = &mut self.tunnels[id];
				assert_eq!(incoming.path(), &tunnel.path);
				assert_eq!(incoming.prefix(), &acceptor.claim().prefix);
				assert_eq!(incoming.metadata(), &who(tunnel.from));
				if let Some(reach) = &tunnel.reach {
					assert!(
						reach.contains(&(*at, incoming.prefix().clone())),
						"{} from {} arrives at {:?} of {at}, not one of {reach:?}",
						tunnel.path,
						tunnel.from,
						incoming.prefix(),
					);
				}
				assert!(
					!tunnel.full.contains(at),
					"{} goes back to {at}, which had no room",
					tunnel.path
				);
				if !tunnel.full.is_empty() {
					assert_eq!(tunnel.taken.take(), Some(Err(RefuseCode::NO_CAPACITY)));
				}
				tunnel.arrived = true;
				self.arrived.push((id, *at, incoming));
			}
		}
		for tunnel in &mut self.tunnels {
			let Said::Awaited(answer) = &mut tunnel.said else {
				continue;
			};
			// scan:allow(error-branch, test): fuzz oracle
			tunnel.said = match answer.poll_accepted(&noop()) {
				Poll::Pending => continue,
				Poll::Ready(Ok(recv)) => {
					assert!(matches!(tunnel.taken, Some(Ok(_))), "only an acceptor accepts");
					tunnel.sides[0].recv = Some(recv);
					Said::Accepted
				}
				Poll::Ready(Err(Error::Refused(code))) => Said::Refused(code),
				Poll::Ready(Err(_)) => Said::Lost,
			};
		}
	}

	/// Take or turn away the `at`th tunnel that arrived.
	fn answer(&mut self, at: usize, refusal: Option<u8>) {
		if at >= self.arrived.len() {
			return;
		}
		let (id, at, incoming) = self.arrived.remove(at);
		let tunnel = &mut self.tunnels[id];
		if matches!(tunnel.said, Said::Unheard) {
			tunnel.said = Said::Lost;
		}
		tunnel.taken = Some(match refusal {
			None => {
				let (send, recv) = incoming.accept();
				tunnel.sides[1].send = Some(send);
				tunnel.sides[1].recv = Some(recv);
				Ok(at)
			}
			Some(code) => {
				let code = RefuseCode(code.into());
				if code == RefuseCode::NO_CAPACITY {
					tunnel.full.push(at);
					if !self.quiet {
						tunnel.reach = None;
					}
				}
				incoming.refuse(code);
				Err(code)
			}
		});
	}

	/// Cut every tunnel that may need what changed, as far as the checks go.
	fn disturb(&mut self) {
		self.tunnels.iter_mut().for_each(|tunnel| tunnel.disturbed = true);
	}

	fn step(&mut self, input: &mut Input<'_>) {
		let op = input.below(20);
		let some = |input: &mut Input<'_>, len: usize| usize::from(input.u8()) % len.max(1);
		match op {
			0 | 1 => {
				let (at, prefix) = (some(input, 5), input.path());
				let own = self.claims.iter().filter(|(end, _)| *end == at);
				if own.clone().count() < CLAIMS && own.clone().all(|(_, held)| held.claim().prefix != prefix) {
					let identity = format!("i{at}").parse().expect("a valid Identity");
					let claim = Accepting::new(prefix).with_identity(identity);
					let acceptor = self.switches[at].accept(claim).expect("not accepted yet");
					self.claims.push((at, acceptor));
					self.stir();
				}
			}
			2 => {
				if !self.claims.is_empty() {
					self.hear();
					let at = some(input, self.claims.len());
					drop(self.claims.remove(at));
					// Those on their way to it are refused, which is no answer of its.
					for tunnel in self.tunnels.iter_mut().filter(|tunnel| tunnel.taken.is_none()) {
						tunnel.reach = None;
					}
					self.stir();
				}
			}
			3..=6 => {
				let (from, path) = (some(input, 5), input.path());
				self.dial(from, path);
			}
			7 | 8 => {
				self.hear();
				let (at, refusal) = (some(input, self.arrived.len()), input.below(8));
				self.answer(
					at,
					match refusal {
						0 => Some(input.u8()),
						1 | 2 => Some(RefuseCode::NO_CAPACITY.0 as u8),
						_ => None,
					},
				);
			}
			9..=11 => {
				let (id, side, len) = (some(input, self.tunnels.len()), some(input, 2), some(input, 80));
				if let Some(tunnel) = self.tunnels.get_mut(id) {
					tunnel.sides[side].write(id, side, len);
				}
			}
			12 | 13 => {
				self.hear();
				let (id, side, len) = (some(input, self.tunnels.len()), some(input, 2), some(input, 80));
				if let Some(tunnel) = self.tunnels.get_mut(id) {
					tunnel.sides[side].read(id, side, len);
				}
			}
			14 => {
				let (id, side) = (some(input, self.tunnels.len()), some(input, 2));
				if let Some(side) = self.tunnels.get_mut(id).map(|tunnel| &mut tunnel.sides[side])
					&& let Some(send) = &mut side.send
				{
					side.finished |= send.finish().is_ok();
				}
			}
			15 => {
				let (id, side, how) = (some(input, self.tunnels.len()), some(input, 2), input.below(3));
				let Some(tunnel) = self.tunnels.get_mut(id) else {
					return;
				};
				tunnel.disturbed = true;
				if how == 1 && side == 0 && matches!(tunnel.said, Said::Awaited(_)) {
					tunnel.said = match tunnel.taken {
						None => Said::Unheard,
						Some(_) => Said::Lost,
					};
				}
				let side = &mut tunnel.sides[side];
				match (how, &mut side.send, &mut side.recv) {
					(0, Some(send), _) => send.reset(input.u8().into()),
					(1, _, Some(recv)) => recv.stop(input.u8().into()),
					(2, ..) => (side.send, side.recv) = (None, None),
					_ => {}
				}
			}
			16 => {
				let (link, side) = (some(input, LINKS.len()), some(input, 2));
				let grant = input.grant();
				if let Some(ends) = &mut self.links[link] {
					ends[side].link.grant(grant.clone());
					ends[side].grant = grant;
					self.stir();
					self.disturb();
				}
			}
			17 => {
				let link = some(input, LINKS.len());
				// Rarely, or little gets anywhere.
				if input.below(4) == 0 && self.links[link].take().is_some() {
					self.stir();
					self.disturb();
				}
			}
			18 => {
				let at = some(input, self.world.running.len());
				let _entered = self.world.clock.enter();
				self.world.running[at].poll(self.world.now);
			}
			_ => self.rest(),
		}
	}

	/// Let the network come to rest.
	fn rest(&mut self) {
		self.world.settle();
		// Past how long a relay keeps a claim that was lost.
		if !self.quiet {
			self.world.pass(Duration::from_secs(120));
		}
		self.quiet = true;
		self.landed = self.tunnels.len();
		self.hear();
		for (id, _, incoming) in &mut self.arrived {
			let tunnel = &mut self.tunnels[*id];
			if matches!(tunnel.said, Said::Unheard) {
				// What was whole when they hung up stays readable, so nothing resets it.
				let ended = tunnel.sides[0].finished || incoming.recv().poll_reset(&noop()).is_ready();
				assert!(
					ended && tunnel.sides[0].over(),
					"one who hangs up before the answer ends both ways"
				);
			}
		}
		for tunnel in &mut self.tunnels {
			if let (Some(reach), Said::Refused(code)) = (&tunnel.reach, &tunnel.said) {
				match tunnel.taken {
					Some(Err(said)) => assert_eq!(*code, said, "as the acceptor said"),
					_ if tunnel.disturbed => {}
					_ => assert!(
						reach.is_empty() && *code == RefuseCode::UNROUTABLE,
						"{code:?} {reach:?}"
					),
				}
			}
		}
	}

	/// Read all that arrives until nothing does, answering nobody.
	fn drain(&mut self) {
		loop {
			let count = |tunnels: &[Tunnel]| -> usize {
				(tunnels.iter())
					.flat_map(|tunnel| &tunnel.sides)
					.map(|side| side.got + usize::from(side.ended))
					.sum()
			};
			let before = count(&self.tunnels);
			for (id, tunnel) in self.tunnels.iter_mut().enumerate() {
				for (side, end) in tunnel.sides.iter_mut().enumerate() {
					end.read(id, side, usize::MAX);
				}
			}
			self.world.settle();
			self.hear();
			if count(&self.tunnels) == before {
				return;
			}
		}
	}

	/// What holds once nothing moves.
	fn check(&mut self) {
		let mut covered = Vec::new();
		for tunnel in &self.tunnels {
			covered.push(match tunnel.taken {
				Some(Ok(to)) => self.covers(tunnel.from, to, &tunnel.path),
				_ => true,
			});
		}
		for (tunnel, covered) in self.tunnels.iter_mut().zip(covered) {
			assert!(
				covered || tunnel.sides.iter_mut().all(Side::over),
				"a tunnel nothing covers is cut: {} from {}",
				tunnel.path,
				tunnel.from
			);
			if tunnel.disturbed || !matches!(tunnel.said, Said::Accepted) {
				continue;
			}
			let [near, far] = &tunnel.sides;
			for (from, to) in [(near, far), (far, near)] {
				assert_eq!(from.sent, to.got, "all that was sent arrives");
				assert_eq!(from.finished, to.ended, "and so does the end");
			}
		}
		for tunnel in &self.tunnels {
			let Some(reach) = tunnel.reach.as_ref().filter(|_| !tunnel.disturbed) else {
				continue;
			};
			assert_eq!(tunnel.arrived, !reach.is_empty(), "{:?} reaches {reach:?}", tunnel.path);
			// Whoever it arrived at has the last word, or has yet to say it.
			let heard = match (tunnel.taken, &tunnel.said) {
				(None, Said::Awaited(_)) => tunnel.arrived,
				(None, Said::Refused(code)) => !tunnel.arrived && *code == RefuseCode::UNROUTABLE,
				(Some(Ok(_)), Said::Accepted) => true,
				(Some(Err(said)), Said::Refused(code)) => *code == said,
				_ => false,
			};
			assert!(heard, "{:?} is not answered as {:?}", tunnel.path, tunnel.taken);
		}
	}
}

/// Dial, accept, and use tunnels between three clients and the two relays that connect them,
/// while claims come and go, grants change, and links close.
///
/// Each reaches the longest prefix claimed, with what the first relay says of its dialer. Every
/// byte arrives in order or the tunnel ends, one that a grant no longer covers is cut, and once
/// everyone lets go, no relay holds any.
pub fn kixel_tunnels(data: &[u8]) {
	let mut input = Input(data);
	let mut network = Network::new();
	// A dial reads the ambient clock.
	let _entered = network.world.clock.enter();
	while !input.done() {
		network.step(&mut input);
	}
	network.rest();
	network.drain();
	network.check();
	let Network {
		mut world,
		switches,
		links,
		claims,
		tunnels,
		arrived,
		..
	} = network;
	drop((tunnels, arrived, claims));
	world.settle();
	for end in links.iter().flatten().flatten() {
		assert!(
			end.port.poll_idle(&noop()).is_ready(),
			"no tunnel outlives both its ends"
		);
	}
	drop(links);
	world.settle();
	let ended = world.running.iter().filter(|running| running.ended).count();
	assert_eq!(ended, LINKS.len() * 4, "every link ends");
	drop(switches);
}

/// Two clients of different relays claim, a third dials the longer claim, and both sides talk.
pub(super) fn seed() -> Vec<u8> {
	[
		&[0, 0, 1, 0, 2, 2, 19][..],
		&[3, 1, 3, 9, 0, 0, 40, 19, 7, 0, 1],
		&[9, 0, 1, 30, 19, 12, 0, 1, 79, 12, 0, 0, 79, 14, 0, 0, 14, 0, 1],
		&[3, 3, 1, 19, 7, 0, 1, 16, 0, 1, 1, 0, 0, 0, 0, 19],
	]
	.concat()
}
