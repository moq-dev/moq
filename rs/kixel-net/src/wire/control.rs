use std::time::Duration;

use super::{DecodeError, Decoder, EncodeError, Encoder, Message};
use crate::{Rate, goaway::MAX_URI};

/// GOAWAY: the sender closes the link soon.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Goaway {
	/// Where to reconnect; empty for the same place.
	pub uri: String,
	/// How long the sender waits before it closes.
	pub timeout: Option<Duration>,
}

impl std::fmt::Debug for Goaway {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The URI may carry credentials.
		f.debug_struct("Goaway")
			.field("uri_len", &self.uri.len())
			.field("timeout", &self.timeout)
			.finish()
	}
}

impl Message for Goaway {
	const TYPED: bool = false;

	fn decode(_: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let uri = body.string(MAX_URI)?.to_string();
		let timeout = body.varint()?.checked_sub(1).map(Duration::from_millis);
		body.finish()?;
		Ok(Self { uri, timeout })
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		if self.uri.len() > MAX_URI {
			return Err(EncodeError);
		}
		body.blob(self.uri.as_bytes());
		let millis = |timeout: Duration| u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
		body.varint(self.timeout.map_or(0, |timeout| millis(timeout).saturating_add(1)));
		Ok(0)
	}
}

/// PROBE: the opener's target, or what the other end's sender measures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Probe {
	pub bitrate: Option<Rate>,
	pub rtt: Option<Duration>,
	pub min_rtt: Option<Duration>,
}

impl Message for Probe {
	const TYPED: bool = false;

	fn decode(_: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let bitrate = body.varint()?;
		let rtt = body.varint()?;
		let min_rtt = body.varint()?.checked_sub(1).map(Duration::from_millis);
		body.finish()?;
		Ok(Self {
			bitrate: (bitrate > 0).then(|| Rate::from_bps(bitrate)),
			rtt: (rtt > 0).then(|| Duration::from_millis(rtt)),
			min_rtt,
		})
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		body.varint(self.bitrate.map_or(0, Rate::as_bps));
		// 0 is unknown, so anything measured is at least a millisecond.
		let millis = |rtt: Duration| u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX).max(1);
		body.varint(self.rtt.map_or(0, millis));
		body.varint(self.min_rtt.map_or(0, |rtt| {
			u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX).saturating_add(1)
		}));
		Ok(0)
	}
}
