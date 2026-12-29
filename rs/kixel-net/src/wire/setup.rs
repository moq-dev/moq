use std::collections::BTreeSet;

use bytes::Bytes;

use super::{DecodeError, Decoder, EncodeError, Encoder, MAX_MESSAGE, Message};
use crate::{NodeId, link::Service};

const NODE: u64 = 0x1;
const PATH: u64 = 0x2;
const COST: u64 = 0x3;
const PRIORITY: u64 = 0x4;
const CREDENTIAL: u64 = 0x5;
const SERVICES: u64 = 0x6;
const PROBE: u64 = 0x7;
const IMPLEMENTATION: u64 = 0x8;
const REACH: u64 = 0x9;

/// The most bytes an Implementation takes.
pub(crate) const MAX_IMPLEMENTATION: usize = 1024;

/// SETUP: what one end of a link says of itself, once.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Setup {
	/// The node the sender forwards as. `None` for one that never forwards.
	pub node: Option<NodeId>,
	/// The request target a client dialed, on a transport that carries none.
	pub path: Option<String>,
	/// What the receiver adds to whatever it learns over the link.
	pub cost: u64,
	/// The most any route over the link ranks at.
	pub priority: i8,
	/// Opaque bytes only whoever makes and checks them reads.
	pub credential: Option<Bytes>,
	/// The services the sender runs.
	pub services: BTreeSet<Service>,
	/// Whether the sender answers PROBE by padding up to its target.
	pub probe: ProbeLevel,
	/// The software the sender runs, as space-separated `name/version` product tokens.
	pub implementation: Option<String>,
	/// The services whose routing Route Streams take CLAIM_REACH from the receiver.
	pub reach: BTreeSet<Service>,
}

/// How one end of a link answers a PROBE. Each level does what the last one does too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ProbeLevel {
	/// It refuses.
	#[default]
	None,
	/// It reports what it measures.
	Report,
	/// It also pads what it sends up to the target.
	Increase,
}

impl Default for Setup {
	fn default() -> Self {
		Self {
			node: None,
			path: None,
			cost: 1,
			priority: 0,
			credential: None,
			services: BTreeSet::new(),
			probe: ProbeLevel::None,
			implementation: None,
			reach: BTreeSet::new(),
		}
	}
}

impl std::fmt::Debug for Setup {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The path may carry a credential in its query.
		f.debug_struct("Setup")
			.field("node", &self.node)
			.field("path_len", &self.path.as_ref().map(String::len))
			.field("cost", &self.cost)
			.field("priority", &self.priority)
			.field("credential_len", &self.credential.as_ref().map(Bytes::len))
			.field("services", &self.services)
			.field("probe", &self.probe)
			.field("implementation", &self.implementation)
			.field("reach", &self.reach)
			.finish()
	}
}

/// A link priority as a wire byte: 128 is neutral.
pub(super) const fn priority_to_wire(priority: i8) -> u8 {
	(priority as u8) ^ 0x80
}

/// The inverse of [`priority_to_wire`].
pub(super) const fn priority_from_wire(priority: u8) -> i8 {
	(priority ^ 0x80) as i8
}

/// Whether `implementation` fits a SETUP: absent is how a sender names none.
pub(crate) fn valid_implementation(implementation: &str) -> bool {
	(1..=MAX_IMPLEMENTATION).contains(&implementation.len())
}

/// Whether `path` is a request target: empty, or absolute, in URI characters alone.
pub(crate) fn valid_target(path: &str) -> bool {
	let (path, query) = path.split_once('?').unwrap_or((path, ""));
	let chars = |text: &str, extra: &[u8]| {
		let bytes = text.as_bytes();
		bytes.iter().enumerate().all(|(at, byte)| match byte {
			b'%' => bytes
				.get(at + 1..at + 3)
				.is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)),
			byte => byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(byte) || extra.contains(byte),
		})
	};
	(path.is_empty() || path.starts_with('/')) && chars(path, b"") && chars(query, b"?")
}

impl Message for Setup {
	const TYPED: bool = false;

	fn decode(_: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let mut setup = Self::default();
		let mut seen = BTreeSet::new();
		// A parameter takes at least its ID and its length.
		for _ in 0..body.count(2)? {
			let id = body.varint()?;
			let mut value = Decoder::new(body.blob(MAX_MESSAGE)?);
			if !seen.insert(id) {
				return Err(DecodeError::Invalid("a duplicate SETUP parameter"));
			}
			match id {
				NODE => {
					let node = NodeId::new(value.varint()?);
					setup.node = Some(node.ok_or(DecodeError::Invalid("Node ID 0"))?);
				}
				PATH => {
					let path = std::str::from_utf8(value.bytes(value.remaining())?)
						.ok()
						.filter(|path| valid_target(path))
						.ok_or(DecodeError::Invalid("an invalid SETUP Path"))?;
					setup.path = Some(path.to_string());
				}
				COST => {
					setup.cost = value.varint()?.min(crate::route::MAX_COST);
					if setup.cost == 0 {
						return Err(DecodeError::Invalid("a zero Cost"));
					}
				}
				PRIORITY => setup.priority = priority_from_wire(value.u8()?),
				CREDENTIAL => {
					let credential = value.bytes(value.remaining())?;
					if credential.is_empty() {
						return Err(DecodeError::Invalid("an empty Credential"));
					}
					setup.credential = Some(Bytes::copy_from_slice(credential));
				}
				SERVICES => {
					while value.remaining() > 0 {
						// One this build has never heard of is one it does not run.
						setup.services.extend(Service::from_id(value.varint()?));
					}
				}
				PROBE => {
					setup.probe = match value.varint()? {
						0 => ProbeLevel::None,
						1 => ProbeLevel::Report,
						_ => ProbeLevel::Increase,
					}
				}
				IMPLEMENTATION => {
					let implementation = std::str::from_utf8(value.bytes(value.remaining())?)
						.ok()
						.filter(|implementation| valid_implementation(implementation))
						.ok_or(DecodeError::Invalid("an invalid SETUP Implementation"))?;
					setup.implementation = Some(implementation.to_string());
				}
				REACH => {
					while value.remaining() > 0 {
						setup.reach.extend(Service::from_id(value.varint()?));
					}
				}
				_ => continue,
			}
			value.finish()?;
		}
		body.finish()?;
		Ok(setup)
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		let mut params: Vec<(u64, Encoder)> = Vec::new();
		let mut param = |id: u64, write: &dyn Fn(&mut Encoder)| {
			let mut value = Encoder::default();
			write(&mut value);
			params.push((id, value));
		};
		if let Some(node) = self.node {
			param(NODE, &|value| value.varint(node.get()));
		}
		if let Some(path) = &self.path {
			param(PATH, &|value| value.bytes(path.as_bytes()));
		}
		if self.cost != 1 {
			param(COST, &|value| value.varint(self.cost));
		}
		if self.priority != 0 {
			param(PRIORITY, &|value| value.u8(priority_to_wire(self.priority)));
		}
		if let Some(credential) = &self.credential {
			param(CREDENTIAL, &|value| value.bytes(credential));
		}
		if !self.services.is_empty() {
			param(SERVICES, &|value| {
				self.services.iter().for_each(|service| value.varint(service.id()));
			});
		}
		if self.probe != ProbeLevel::None {
			param(PROBE, &|value| value.varint(self.probe as u64));
		}
		if let Some(implementation) = &self.implementation {
			param(IMPLEMENTATION, &|value| value.bytes(implementation.as_bytes()));
		}
		if !self.reach.is_empty() {
			param(REACH, &|value| {
				self.reach.iter().for_each(|service| value.varint(service.id()));
			});
		}
		body.varint(params.len() as u64);
		for (id, value) in params {
			body.varint(id);
			body.blob(&value.into_inner());
		}
		Ok(0)
	}
}
