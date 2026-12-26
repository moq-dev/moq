//! The LAN advertisements behind each mDNS dial.

use std::collections::HashMap;

use super::{DialCommand, DialTarget, PeerKey};

#[cfg(test)]
mod test;

/// Every LAN peer this node dials, by the key it dials it under.
///
/// Discovery tells peers apart by the id they advertise verbatim, and several ids can spell one
/// key, such as when a relay restarts with another `?cost=`. The latest decides how the peer is
/// dialed, and the dial ends with the last one.
#[derive(Default)]
pub(super) struct Adverts(HashMap<PeerKey, Vec<(String, DialTarget)>>);

impl Adverts {
	/// The peer advertised as `id` appeared or changed.
	pub fn found(&mut self, id: String, target: DialTarget) -> DialCommand {
		let adverts = self.0.entry(target.key.clone()).or_default();
		adverts.retain(|(other, _)| *other != id);
		adverts.push((id, target.clone()));
		DialCommand::Found(Box::new(target))
	}

	/// The advertisement of `id` went away. `None` when no dial followed it.
	pub fn lost(&mut self, id: &str) -> Option<DialCommand> {
		let key = PeerKey::canonicalize(id);
		let adverts = self.0.get_mut(&key)?;
		let index = adverts.iter().position(|(other, _)| other == id)?;
		adverts.remove(index);
		match adverts.last() {
			Some((_, target)) => Some(DialCommand::Found(Box::new(target.clone()))),
			None => {
				self.0.remove(&key);
				Some(DialCommand::Lost(key))
			}
		}
	}
}
