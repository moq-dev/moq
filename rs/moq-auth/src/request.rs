use kio::clock::Wall;
use serde::{Deserialize, Serialize};
use serde_with::base64::{Base64, UrlSafe};
use serde_with::formats::Unpadded;
use serde_with::{DurationSecondsWithFrac, serde_as};
use std::net::SocketAddr;
use std::time::Duration;

use crate::lease::Reason;

/// Everything a relay knows about a session, sent to the auth server on every event.
///
/// Nothing is parsed on the relay's behalf: the server keys policy on the raw
/// [`path`](Self::path), [`query`](Self::query), and [`token`](Self::token), so no
/// query parameter is special and a credential can be whatever the server understands. The same shape carries
/// every [`Event`]; an `end` adds what the session did.
#[serde_with::skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct Request {
	/// Random 128-bit hex, unique per session; the key every event for it shares.
	pub id: String,

	/// Which lifecycle event this is, with the attached credential it concerns and what an
	/// `end` carries.
	#[serde(flatten)]
	pub event: Event,

	/// The operator's name for the relay asking.
	pub node: String,

	/// The relay software asking, as `name/version` product tokens (`moq-relay/0.22.0`),
	/// so a server can tell which grant fields it reads before answering. Absent from a
	/// relay older than 0.22, which also ignores a grant field it does not know.
	pub relay: Option<String>,

	/// How the session reached the relay.
	pub transport: Transport,

	/// The peer's socket address, absent on a transport without one (a unix socket).
	pub remote: Option<SocketAddr>,

	/// The relay's socket address the session arrived on, absent likewise.
	pub local: Option<SocketAddr>,

	/// The SNI that selected the relay's certificate, absent without TLS or SNI.
	///
	/// The client picks it among the names the relay serves, so a hostname-scoped
	/// server binds the tenant to the credential, not to this alone.
	pub server_name: Option<String>,

	/// The host the client dialed, without its port: the `Host` header or URL authority on
	/// HTTP, WebSocket, and WebTransport, the SNI on raw QUIC and `tls://`. Client-chosen
	/// even over plaintext, so bind the tenant to the credential, not to this alone.
	pub host: Option<String>,

	/// The negotiated application protocol, including the moq version.
	pub alpn: Option<String>,

	/// The path exactly as dialed.
	pub path: String,

	/// The raw query string, without the leading `?`.
	pub query: Option<String>,

	/// The credential the client presented: the Token of its SETUP, or on an
	/// [`Attach`](Event::Attach) (and that credential's revalidations and end) the one it
	/// attached in band, with `query` left as the connection dialed it.
	pub token: Option<Token>,

	/// The direction the client declared at SETUP; absent means both.
	pub role: Option<Role>,

	/// The implementation the client declared at SETUP, as space-separated `name/version`
	/// product tokens (`moq-net-js/0.4.2`). Client-chosen; absent when it declared none.
	pub implementation: Option<String>,

	/// The verified client certificate, when one was presented.
	pub tls: Option<Peer>,

	/// The peer's identity as a transport outside X.509 verified it, such as a public
	/// key its handshake proved, in whatever text form that transport names keys.
	///
	/// Verified by the transport, never client-chosen: an embedder accepting sessions on
	/// a transport of its own sets it from that transport's handshake, and none of the
	/// relay's own listeners do. Like [`tls`](Self::tls), it admits nothing by itself.
	/// Absent from a relay that predates it.
	pub identity: Option<String>,

	/// Whether the session holds any broadcast announced to the relay, as of this event.
	///
	/// Absent until the session first publishes, `true` while it does, and `false` once its
	/// last broadcast ends. Each change sends a [`Revalidate`](Event::Revalidate) under a grant
	/// that carries [`revalidate`](crate::Grant::revalidate), so a server can cap a tenant's
	/// concurrent publishers: refuse or narrow a session that starts publishing past the cap,
	/// and free its place on `false` or its [`End`](Event::End). Also absent for a cluster link, and from a relay that predates it.
	pub publishing: Option<bool>,

	/// On an [`End`](Event::End) whose reason is [`Forbidden`](Reason::Forbidden), the
	/// detail of the refusal that ended it. Absent otherwise, and from a relay that predates it.
	pub detail: Option<crate::refusal::Detail>,
}

impl std::fmt::Debug for Request {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Request")
			.field("id", &self.id)
			.field("event", &self.event)
			.field("node", &self.node)
			.field("relay", &self.relay)
			.field("transport", &self.transport)
			.field("remote", &self.remote)
			.field("local", &self.local)
			.field("server_name", &self.server_name)
			.field("host", &self.host)
			.field("alpn", &self.alpn)
			.field("path", &self.path)
			// The contract permits credentials under any query key.
			.field("query", &self.query.as_ref().map(|_| "..."))
			.field("token", &self.token)
			.field("role", &self.role)
			.field("implementation", &self.implementation)
			.field("tls", &self.tls)
			.field("identity", &self.identity)
			.field("publishing", &self.publishing)
			.field("detail", &self.detail)
			.finish()
	}
}

impl Request {
	/// A `connect` for a fresh session, minting a random 128-bit hex id.
	///
	/// Set the remaining fields on the returned value; the struct is
	/// `#[non_exhaustive]`, so this stays the way to build one as fields are added.
	pub fn new(node: impl Into<String>, transport: Transport, path: impl Into<String>) -> Self {
		Self {
			id: random_id(),
			event: Event::Connect,
			node: node.into(),
			relay: None,
			transport,
			remote: None,
			local: None,
			server_name: None,
			host: None,
			alpn: None,
			path: path.into(),
			query: None,
			token: None,
			role: None,
			implementation: None,
			tls: None,
			identity: None,
			publishing: None,
			detail: None,
		}
	}
}

/// A random 128-bit hex id, naming a session or a credential attached to one.
pub(crate) fn random_id() -> String {
	let mut bytes = [0u8; 16];
	rind::rand::fill(&mut bytes).expect("failed to generate a session id");
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A credential a client presented, unparsed: a SETUP Token (an `AUTHORIZATION TOKEN` on
/// moq-transport) or one attached in band.
#[serde_as]
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct Token {
	/// The moq-transport Token Type, naming how [`value`](Self::value) is encoded.
	pub kind: u64,
	/// The token bytes, base64url without padding on the wire.
	#[serde_as(as = "Base64<UrlSafe, Unpadded>")]
	pub value: Vec<u8>,
}

impl std::fmt::Debug for Token {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Token(kind={}, <{} bytes>)", self.kind, self.value.len())
	}
}

impl Token {
	/// A credential of Token Type `kind` holding `value`.
	pub fn new(kind: u64, value: impl Into<Vec<u8>>) -> Self {
		Self {
			kind,
			value: value.into(),
		}
	}

	/// Token Type 0: a format negotiated out of band; `moq auth serve` reads it as a JWT.
	pub const OUT_OF_BAND: u64 = 0x0;
	/// Token Type 1: a Common Access Token.
	pub const CAT: u64 = 0x1;
}

/// The lifecycle moment a [`Request`] reports.
///
/// A credential attached to a connection has its own lifecycle, named by `auth`: required
/// on its [`Attach`](Self::Attach) and carried by its revalidations and end. An event
/// without `auth` concerns the connection itself, whose end ends every attachment.
///
/// A server refuses an event it does not know: the grant answers the question the
/// event asks, and a server that guesses answers a question nobody asked.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "lowercase")]
#[non_exhaustive]
pub enum Event {
	/// A session was accepted and asks to be admitted.
	Connect,
	/// The grant asked to be re-checked on its cadence.
	Revalidate {
		/// The attached credential re-checked; absent for the connection itself.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		auth: Option<String>,
	},
	/// The session, or a credential attached to it, closed.
	End {
		/// The attached credential that ended; absent when the connection did.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		auth: Option<String>,
		/// Why it closed.
		reason: Reason,
		/// How long it was admitted.
		#[serde_as(as = "DurationSecondsWithFrac<f64>")]
		duration: Duration,
		/// What it moved.
		bytes: Bytes,
	},
	/// Another credential asks to join the connection.
	Attach {
		/// The attached credential's own identity, random 128-bit hex, which its
		/// revalidations and end carry.
		auth: String,
	},
}

impl Event {
	/// The attached credential this event concerns, `None` for the connection itself.
	pub fn auth(&self) -> Option<&str> {
		match self {
			Self::Connect => None,
			Self::Attach { auth } => Some(auth),
			Self::Revalidate { auth } | Self::End { auth, .. } => auth.as_deref(),
		}
	}
}

/// How a session reached the relay, including QUIC, relay HTTP, and gateways.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Transport {
	/// A native QUIC connection.
	Quic,
	/// A WebSocket connection using qmux framing.
	WebSocket,
	/// A plaintext TCP connection using qmux framing.
	Tcp,
	/// A Unix domain socket using qmux framing.
	Unix,
	/// A one-shot HTTP request on the relay's web listener (`/fetch`, `/announced`),
	/// admitted and ended within the request.
	Http,
	/// An RTMP gateway session.
	Rtmp,
	/// An SRT gateway session.
	Srt,
	/// A WebRTC session: a WHIP or WHEP gateway, or MoQ over a data channel.
	WebRtc,
	/// A WebTransport connection over HTTP/3.
	WebTransport,
	/// A TCP connection using qmux framing inside TLS, a `tls://` stream link.
	Tls,
	/// A transport the embedding application accepts sessions on itself and hands to
	/// the relay; [`Request::identity`] names the peer it verified, if any.
	// Numbered past `Unknown`, which keeps its released discriminant: serde needs
	// `#[serde(other)]` on the last variant.
	Embedded = 11,
	/// A transport name this auth server does not recognize.
	#[serde(other)]
	Unknown = 10,
}

impl Transport {
	/// The stable lowercase name, the same one the wire carries.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Quic => "quic",
			Self::WebSocket => "websocket",
			Self::Tcp => "tcp",
			Self::Tls => "tls",
			Self::Unix => "unix",
			Self::Http => "http",
			Self::Rtmp => "rtmp",
			Self::Srt => "srt",
			Self::WebRtc => "webrtc",
			Self::WebTransport => "webtransport",
			Self::Embedded => "embedded",
			Self::Unknown => "unknown",
		}
	}
}

impl std::fmt::Display for Transport {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

/// The single direction a client declared at SETUP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Role {
	/// The client will publish; the relay consumes.
	Publisher,
	/// The client will subscribe; the relay publishes.
	Subscriber,
}

/// The verified client certificate a session presented, as facts for the server to
/// decide on. Presenting one admits nothing by itself.
#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct Peer {
	/// The first SAN DNS name, else the CN, else the fingerprint, so it is never empty.
	///
	/// Those three sources fold into one string a server cannot tell apart; match on
	/// [`fingerprint`](Self::fingerprint) when identity must be exact.
	pub name: String,
	/// SHA-256 of the leaf certificate, hex.
	pub fingerprint: String,
	/// SHA-256 of the leaf, then of each certificate the leaf provably descends from,
	/// nearest first, hex, ending at the root the relay's listener verified it against
	/// whether or not the client sent it. A certificate only lands here when its key
	/// signed a link up from the leaf, so a client cannot claim an intermediate by
	/// sending it.
	///
	/// Empty from a relay that predates it: read that as the leaf alone.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub chain: Vec<String>,
	/// When the [`chain`](Self::chain) ends: the earliest `notAfter` on it, except its
	/// root's, which the relay trusts whatever its dates. The leaf's own `notAfter` when the
	/// relay's listener has no roots. The relay admits nothing on the certificate from then
	/// on. A relay that predates this reports the leaf's `notAfter`.
	#[serde_as(as = "Option<kio::clock::serde::UnixSeconds>")]
	pub expires: Option<Wall>,
	/// The issuer's distinguished name.
	pub issuer: String,
	/// The leaf certificate's serial in lowercase hex without leading zeros, or "0" for zero.
	#[serde(default)]
	pub serial: Option<String>,
}

impl Peer {
	/// A peer named `name` whose leaf certificate hashes to `fingerprint`, with no chain,
	/// expiry, issuer, or serial yet.
	pub fn new(name: impl Into<String>, fingerprint: impl Into<String>) -> Self {
		Self {
			name: name.into(),
			fingerprint: fingerprint.into(),
			chain: Vec::new(),
			expires: None,
			issuer: String::new(),
			serial: None,
		}
	}
}

/// Byte totals for a session, both directions from the relay's point of view.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bytes {
	/// Bytes the relay sent to the peer.
	pub sent: u64,
	/// Bytes the relay received from the peer.
	pub received: u64,
}

#[cfg(test)]
mod test;
