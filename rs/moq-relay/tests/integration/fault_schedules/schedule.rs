//! What one case runs: the cluster, who publishes and reads where, and which faults hit when.

use std::{collections::BTreeSet, time::Duration};

use proptest::prelude::*;
use serde::{Deserialize, Serialize};

use super::{COLLAPSE_RECOVERY, RECOVERY};

/// Clients of each broadcast: its publisher, then one reader of each kind.
pub const ROLES: [Role; 4] = [Role::Publisher, Role::Live, Role::Ordered, Role::Fetch];

/// When the first fault may start: once every client has joined.
pub const FIRST: Duration = RECOVERY;
/// How long after [`FIRST`] a fault may still start.
const SPAN: u64 = 10_000;
/// How long a fault lasts, from shorter than a stale probe to past the idle timeout.
const LASTS: std::ops::Range<u64> = 100..4_000;

/// What a client does with its broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Role {
	Publisher,
	/// Reads the live edge, giving up on a group once it is [`super::BUDGET`] behind.
	Live,
	/// Reads every group in key order, or an explicit gap.
	Ordered,
	/// Reads the newest group only, and fetches every group it missed.
	Fetch,
}

/// A client's slot. A client that vanishes is replaced in its slot, on a host of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Client {
	pub broadcast: usize,
	pub role: Role,
}

/// A network path, impaired both ways at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Link {
	/// Between two relays, the lower first.
	Peer(usize, usize),
	/// Between a client and the relay it dials.
	Client(Client),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
	/// The link carries nothing, then heals.
	Partition(Link),
	/// The link serves less than one broadcast's bitrate behind a deep, finite queue.
	Collapse(Link),
	/// The relay dies without a word, then a fresh one takes its address.
	Restart(usize),
	/// The client goes silent for good, then another takes its place.
	Vanish(Client),
}

/// One fault, in milliseconds from the start of the run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Fault {
	pub at: u64,
	pub lasts: u64,
	pub kind: Kind,
}

impl Fault {
	pub fn start(&self) -> Duration {
		Duration::from_millis(self.at)
	}

	pub fn end(&self) -> Duration {
		Duration::from_millis(self.at + self.lasts)
	}
}

/// Which relay each of a broadcast's clients dials, in [`ROLES`] order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Broadcast {
	pub relays: [usize; ROLES.len()],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Case {
	/// Relays, each peered with every other.
	pub relays: usize,
	/// The one-way latency of every path, in milliseconds.
	pub latency: u64,
	pub broadcasts: Vec<Broadcast>,
	pub faults: Vec<Fault>,
}

/// Every case a sweep draws from, shrinking toward fewer, shorter faults and fewer relays.
pub fn cases() -> impl Strategy<Value = Case> {
	(2..=3usize).prop_flat_map(|relays| {
		let broadcast = proptest::array::uniform4(0..relays).prop_map(|relays| Broadcast { relays });
		(
			Just(relays),
			5..40u64,
			proptest::collection::vec(broadcast, 2),
			proptest::collection::vec(fault(relays), 1..=5),
		)
			.prop_map(|(relays, latency, broadcasts, faults)| Case {
				relays,
				latency,
				broadcasts,
				faults,
			})
	})
}

fn fault(relays: usize) -> impl Strategy<Value = Fault> {
	let client = (0..2usize, proptest::sample::select(ROLES.to_vec()))
		.prop_map(|(broadcast, role)| Client { broadcast, role })
		.boxed();
	let peer = (0..relays, 1..relays).prop_map(move |(a, offset)| {
		let b = (a + offset) % relays;
		Link::Peer(a.min(b), a.max(b))
	});
	let link = prop_oneof![peer, client.clone().prop_map(Link::Client)].boxed();
	let kind = prop_oneof![
		link.clone().prop_map(Kind::Partition),
		link.prop_map(Kind::Collapse),
		(0..relays).prop_map(Kind::Restart),
		client.prop_map(Kind::Vanish),
	];
	(0..SPAN, LASTS, kind).prop_map(|(at, lasts, kind)| Fault {
		at: FIRST.as_millis() as u64 + at,
		lasts,
		kind,
	})
}

/// A span of the run, from its start.
type Span = std::ops::Range<Duration>;

impl Case {
	/// Every client slot.
	pub fn clients(&self) -> impl Iterator<Item = Client> + '_ {
		(0..self.broadcasts.len()).flat_map(|broadcast| ROLES.map(|role| Client { broadcast, role }))
	}

	/// The relay `client` dials.
	pub fn relay(&self, client: Client) -> usize {
		self.broadcasts[client.broadcast].relays[client.role as usize]
	}

	/// How long after a fault heals until its flow is whole again.
	pub fn recovery(&self) -> Duration {
		match self.faults.iter().any(|fault| matches!(fault.kind, Kind::Collapse(_))) {
			true => COLLAPSE_RECOVERY,
			false => RECOVERY,
		}
	}

	/// The relays `reader` and its publisher dial.
	fn ends(&self, reader: Client) -> BTreeSet<usize> {
		let publisher = Client {
			role: Role::Publisher,
			..reader
		};
		BTreeSet::from([self.relay(publisher), self.relay(reader)])
	}

	/// Whether a fault of `kind` hits `reader`'s flow while it is routed directly.
	fn touches(&self, reader: Client, kind: Kind) -> bool {
		match kind {
			Kind::Vanish(client) | Kind::Partition(Link::Client(client)) | Kind::Collapse(Link::Client(client)) => {
				client.broadcast == reader.broadcast && (client.role == reader.role || client.role == Role::Publisher)
			}
			Kind::Restart(relay) => self.ends(reader).contains(&relay),
			Kind::Partition(Link::Peer(a, b)) | Kind::Collapse(Link::Peer(a, b)) => {
				self.ends(reader) == BTreeSet::from([a, b])
			}
		}
	}

	/// Whether a link `reader`'s flow crosses collapsed, and healed by `at`.
	pub fn collapsed(&self, reader: Client, at: Duration) -> bool {
		(self.faults.iter())
			.filter(|fault| matches!(fault.kind, Kind::Collapse(_)) && fault.end() <= at)
			.any(|fault| self.touches(reader, fault.kind))
	}

	/// The spans in which `reader` may miss groups or read them late: while it joins, and from
	/// the start of each fault on its flow until [`Self::recovery`] past its end.
	///
	/// A flow is its two clients, their links and relays, and the direct link between those
	/// relays. Once that link is disturbed the flow may cross the third relay, so faults there
	/// count while it is, and no longer.
	pub fn disturbed(&self, reader: Client) -> Vec<Span> {
		let ends = self.ends(reader);
		// Another client's fault never reaches this flow, whichever way it is routed.
		let detours = |kind: Kind| {
			ends.len() == 2
				&& matches!(
					kind,
					Kind::Restart(_) | Kind::Partition(Link::Peer(..)) | Kind::Collapse(Link::Peer(..))
				)
		};

		let recovery = self.recovery();
		let span = |fault: &Fault| fault.start()..fault.end() + recovery;
		let (direct, mut rest): (Vec<&Fault>, Vec<&Fault>) =
			self.faults.iter().partition(|fault| self.touches(reader, fault.kind));
		rest.retain(|fault| detours(fault.kind));
		let mut spans = vec![Duration::ZERO..RECOVERY];
		spans.extend(direct.into_iter().map(span));
		// A detour's fault prolongs the disturbance, which may take in another's.
		loop {
			let before = spans.len();
			rest.retain(|fault| {
				let fault = span(fault);
				let hit = spans[1..].iter().any(|span| overlaps(span, &fault));
				if hit {
					spans.push(fault);
				}
				!hit
			});
			if spans.len() == before {
				return spans;
			}
		}
	}

	/// Whether `kind` cuts the direct peer link of a reader's flow, with a third relay to go around.
	pub fn detours(&self, reader: Client, kind: Kind) -> bool {
		let publisher = Client {
			role: Role::Publisher,
			..reader
		};
		let ends = BTreeSet::from([self.relay(publisher), self.relay(reader)]);
		self.relays > 2
			&& reader.role != Role::Publisher
			&& matches!(kind, Kind::Partition(Link::Peer(a, b)) if ends == BTreeSet::from([a, b]))
	}

	/// Whether media crosses `link` from its first end to its second, and back, while every
	/// flow takes its direct route. A client link's first end is the client.
	pub fn carries(&self, link: Link) -> [bool; 2] {
		match link {
			Link::Client(client) => {
				let publishes = client.role == Role::Publisher;
				[publishes, !publishes]
			}
			Link::Peer(a, b) => [(a, b), (b, a)].map(|(from, to)| {
				self.broadcasts
					.iter()
					.any(|broadcast| broadcast.relays[0] == from && broadcast.relays[1..].contains(&to))
			}),
		}
	}

	/// Whether another fault's disturbance reaches `fault`, so its own effect may not show.
	pub fn masked(&self, index: usize) -> bool {
		let fault = &self.faults[index];
		self.faults.iter().enumerate().any(|(other, against)| {
			other != index
				&& overlaps(
					&(against.start()..against.end() + self.recovery()),
					&(fault.start()..fault.end()),
				)
		})
	}
}

pub fn overlaps(a: &Span, b: &Span) -> bool {
	a.start < b.end && b.start < a.end
}
