//! Exhaustively stamp the real [`Discontinuities`] as a broadcast's renditions come, get
//! reconfigured, leave, and are held by recording cursors across publisher-run restarts.
//!
//! While a `(kind, name)` stays live, some rendition alive carrying it, each segment's sequence is
//! at least the one before it, and greater after a break or a restart: a reconfigured
//! rendition's replacement never lists a lower sequence than its predecessor. A key's sequence is
//! forgotten only at a register finding nothing alive carrying it, so a name coming back in that
//! register keeps its count.

use std::collections::{BTreeMap, BTreeSet};

use klaw::{Disabled, Machine};

use super::{Discontinuities, Key};
use crate::export::Kind;

/// The most renditions created, restarts, and segments stamped.
const IDENTITIES: usize = 3;
const RESTARTS: usize = 2;
const STAMPS: usize = 4;

/// A video and an audio rendition sharing a name, which count apart.
fn identity_key(index: usize) -> Key {
	let kind = [Kind::Video, Kind::Audio][index];
	(kind, "a".to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	/// The catalog lists rendition `.0`, absent from the set.
	Add(usize),
	/// The catalog reconfigures it: a replacement takes its place in the set.
	Reconfigure(usize),
	/// The catalog drops it.
	Remove(usize),
	/// A recording cursor takes the set's rendition, keeping it alive.
	Hold(usize),
	/// Every cursor drops.
	Release,
	/// Identity `.0` lists a segment, starting a new discontinuity if `.1`.
	Stamp(usize, bool),
	Restart,
}

/// A rendition created, and who keeps it alive.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Identity {
	key: usize,
	listed: bool,
	held: bool,
}

impl Identity {
	fn alive(&self) -> bool {
		self.listed || self.held
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Model {
	counts: Discontinuities,
	identities: Vec<Identity>,
	restarts: usize,
	stamps: usize,
	/// Each live key's newest sequence, and whether it must grow: a restart came since.
	newest: BTreeMap<usize, (u64, bool)>,
	broken: Option<&'static str>,
}

impl Model {
	fn new() -> Self {
		Self {
			counts: Discontinuities::default(),
			identities: Vec::new(),
			restarts: 0,
			stamps: 0,
			newest: BTreeMap::new(),
			broken: None,
		}
	}

	fn listed(&self, key: usize) -> Option<usize> {
		self.identities.iter().position(|i| i.listed && i.key == key)
	}

	/// What [`Producer::register`](super::Producer::register) prunes to once it adds a rendition.
	fn register(&mut self, key: usize) {
		self.identities.push(Identity {
			key,
			listed: true,
			held: false,
		});
		let live: BTreeSet<Key> = (self.identities.iter())
			.filter(|i| i.alive())
			.map(|i| identity_key(i.key))
			.collect();
		self.counts.retain(&live);
	}

	/// Forget the newest sequence of a key nothing alive carries anymore.
	fn prune(&mut self) {
		let identities = &self.identities;
		self.newest
			.retain(|key, _| identities.iter().any(|i| i.key == *key && i.alive()));
	}
}

impl Machine for Model {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if self.broken.is_some() {
			return Err(Disabled);
		}
		let fresh = self.identities.len() < IDENTITIES;
		match event {
			Event::Add(key) if fresh && self.listed(key).is_none() => cx.mutate().register(key),
			Event::Reconfigure(key) if fresh => {
				let old = self.listed(key).ok_or(Disabled)?;
				let next = cx.mutate();
				next.identities[old].listed = false;
				next.register(key);
			}
			Event::Remove(key) => {
				let old = self.listed(key).ok_or(Disabled)?;
				cx.mutate().identities[old].listed = false;
			}
			Event::Hold(key) => {
				let listed = self.listed(key).ok_or(Disabled)?;
				if self.identities[listed].held {
					return Err(Disabled);
				}
				cx.mutate().identities[listed].held = true;
			}
			Event::Release => {
				if !self.identities.iter().any(|i| i.held) {
					return Err(Disabled);
				}
				for identity in &mut cx.mutate().identities {
					identity.held = false;
				}
			}
			Event::Stamp(identity, broken) if self.stamps < STAMPS => {
				let identity = self.identities.get(identity).filter(|i| i.alive()).ok_or(Disabled)?;
				let key = identity.key;
				let next = cx.mutate();
				next.stamps += 1;
				let sequence = next.counts.stamp(&identity_key(key), broken);
				if let Some((newest, grow)) = next.newest.get(&key)
					&& (sequence < *newest || ((broken || *grow) && sequence == *newest))
				{
					next.broken = Some("DiscontinuityMonotonic");
				}
				next.newest.insert(key, (sequence, false));
			}
			Event::Restart if self.restarts < RESTARTS => {
				let next = cx.mutate();
				next.restarts += 1;
				next.counts.restart();
				for (_, grow) in next.newest.values_mut() {
					*grow = true;
				}
			}
			_ => return Err(Disabled),
		}
		cx.mutate().prune();
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.broken.map_or(Ok(()), Err)
	}

	fn events(&self, out: &mut Vec<Event>) {
		for key in 0..2 {
			out.extend([
				Event::Add(key),
				Event::Reconfigure(key),
				Event::Remove(key),
				Event::Hold(key),
			]);
		}
		out.extend([Event::Release, Event::Restart]);
		for identity in 0..self.identities.len() {
			out.extend([Event::Stamp(identity, false), Event::Stamp(identity, true)]);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive rendition search")]
fn discontinuities_never_go_back() {
	let stats = klaw::checker(Model::new()).check().unwrap().stats;
	assert!(stats.distinct > 1_000, "{stats:?}");
	// A predecessor a cursor holds stamps after its replacement did, and a replacement stamps
	// after a restart.
	let found = klaw::checker(Model::new())
		.find(|m| {
			m.identities.len() >= 2
				&& m.identities[0].held
				&& !m.identities[0].listed
				&& m.restarts > 0
				&& m.stamps >= 3
		})
		.unwrap();
	assert!(found.is_some());
}
