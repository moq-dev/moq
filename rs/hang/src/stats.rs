//! Publisher media and transport snapshots.
use crate::snapshot::{Millis, Number, is_zero};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

#[cfg(test)]
mod test;

/// The publisher snapshot track an import names in its catalog's `stats` section.
pub const TRACK: &str = "stats.json";

/// One cumulative publisher report, keyed by the catalog's rendition IDs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(default, rename_all = "camelCase")]
#[serde(bound(serialize = "E: Serialize", deserialize = "E: serde::de::DeserializeOwned + Default"))]
#[non_exhaustive]
pub struct Snapshot<E = ()> {
	/// The reporting connection's transport measurements.
	#[serde(skip_serializing_if = "Transport::is_empty")]
	pub transport: Transport,
	/// The contribution connection feeding this broadcast, such as SRT.
	#[serde(skip_serializing_if = "Ingest::is_empty")]
	pub ingest: Ingest,
	/// Per-rendition counters, including entries with all counters reset to zero.
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub renditions: BTreeMap<String, Rendition>,
	/// Application-defined root sections flattened beside the media report.
	#[serde(flatten)]
	pub ext: E,
}

/// Cumulative counters for one locally published rendition.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(default, rename_all = "camelCase")]
#[non_exhaustive]
pub struct Rendition {
	/// Cumulative frames sent.
	#[serde_as(as = "Number")]
	#[serde(skip_serializing_if = "is_zero")]
	pub frames: u64,
	/// Cumulative media payload bytes sent.
	#[serde_as(as = "Number")]
	#[serde(skip_serializing_if = "is_zero")]
	pub bytes: u64,
	/// Cumulative keyframes sent.
	#[serde_as(as = "Number")]
	#[serde(skip_serializing_if = "is_zero")]
	pub keyframes: u64,
	/// Cumulative frames skipped before sending.
	#[serde_as(as = "Number")]
	#[serde(skip_serializing_if = "is_zero")]
	pub skipped: u64,
	/// Latest target encoder bitrate, in bits per second.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bitrate: Option<u64>,
}
/// The reporting connection's transport, gauges and cumulative counters.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(default, rename_all = "camelCase")]
#[non_exhaustive]
pub struct Transport {
	/// Latest round-trip time.
	#[serde_as(as = "Option<Millis>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rtt: Option<Duration>,
	/// Latest estimated connection bitrate in the direction the reported media crosses it, in bits
	/// per second: a publisher's send rate, a viewer's receive rate.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rate: Option<u64>,
	/// Cumulative bytes reported lost by the transport.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lost_bytes: Option<u64>,
	/// Cumulative packets reported lost by the transport.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lost_packets: Option<u64>,
	/// Cumulative bytes the connection sent across every broadcast it carries, as its stack counts
	/// them: native QUIC includes overhead and retransmissions, WebTransport in a browser does not.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sent_bytes: Option<u64>,
	/// Times the sender ran out of connection credit (`MAX_DATA`) with a write waiting.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub credit_stalls: Option<u64>,
	/// Cumulative time blocked on connection credit, counting overlapping waits once.
	#[serde_as(as = "Option<Millis>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub credit_stalled: Option<Duration>,
	/// The network transport carrying this session. Unknown names read as absent.
	#[serde(
		deserialize_with = "deserialize_transport_kind",
		skip_serializing_if = "Option::is_none"
	)]
	pub transport: Option<TransportKind>,
	/// How long the reporter has run when the snapshot is taken, on its monotonic clock. The
	/// difference between two reports is the time their counters span, however late either arrived.
	#[serde_as(as = "Option<Millis>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub uptime: Option<Duration>,
	/// Age of the transport sample when the snapshot was taken.
	#[serde_as(as = "Option<Millis>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub age: Option<Duration>,
}
impl Transport {
	/// Whether the observer has no transport measurements to encode.
	pub(crate) fn is_empty(&self) -> bool {
		self.rtt.is_none()
			&& self.rate.is_none()
			&& self.lost_bytes.is_none()
			&& self.lost_packets.is_none()
			&& self.sent_bytes.is_none()
			&& self.credit_stalls.is_none()
			&& self.credit_stalled.is_none()
			&& self.transport.is_none()
			&& self.uptime.is_none()
			&& self.age.is_none()
	}
}

/// The transport kinds currently used by native and browser implementations.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum TransportKind {
	/// MoQ directly over QUIC.
	Quic,
	/// WebTransport over HTTP/3.
	WebTransport,
	/// QMux over WebSocket.
	WebSocket,
	/// QMux over plaintext TCP.
	Tcp,
	/// QMux over TLS on TCP.
	Tls,
	/// QMux over a Unix domain socket.
	Unix,
}

impl TransportKind {
	/// Look up a transport by its wire name, ignoring kinds this reader does not know.
	pub fn from_name(name: &str) -> Option<Self> {
		Some(match name {
			"quic" => Self::Quic,
			"webtransport" => Self::WebTransport,
			"websocket" => Self::WebSocket,
			"tcp" => Self::Tcp,
			"tls" => Self::Tls,
			"unix" => Self::Unix,
			_ => return None,
		})
	}
}

fn deserialize_transport_kind<'de, D>(deserializer: D) -> Result<Option<TransportKind>, D::Error>
where
	D: serde::Deserializer<'de>,
{
	Ok(Option::<String>::deserialize(deserializer)?
		.as_deref()
		.and_then(TransportKind::from_name))
}

/// The link of the contribution connection feeding a broadcast, as its receiving end measures it.
/// Counters are cumulative over that connection, and each field is absent until measured.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(default, rename_all = "camelCase")]
#[non_exhaustive]
pub struct Ingest {
	/// Latest smoothed round-trip time.
	#[serde_as(as = "Option<Millis>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rtt: Option<Duration>,
	/// Cumulative packets found missing on arrival, repaired or not.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lost_packets: Option<u64>,
	/// Cumulative packets received again to repair loss.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub retransmitted_packets: Option<u64>,
	/// Cumulative packets given up on as too late, each a hole in the media.
	#[serde_as(as = "Option<Number>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub dropped_packets: Option<u64>,
	/// Latest span of received media awaiting release.
	#[serde_as(as = "Option<Millis>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub buffer: Option<Duration>,
}
impl Ingest {
	/// Whether the contribution connection has no measurements to encode.
	pub(crate) fn is_empty(&self) -> bool {
		self.rtt.is_none()
			&& self.lost_packets.is_none()
			&& self.retransmitted_packets.is_none()
			&& self.dropped_packets.is_none()
			&& self.buffer.is_none()
	}
}
