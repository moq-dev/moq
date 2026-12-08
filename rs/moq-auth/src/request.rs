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
	/// The certificate's notAfter.
	#[serde_as(as = "Option<kio::clock::serde::UnixSeconds>")]
	pub expires: Option<Wall>,
	/// The issuer's distinguished name.
	pub issuer: String,
}

impl Peer {
	/// A peer named `name` whose leaf certificate hashes to `fingerprint`, with no chain,
	/// expiry, or issuer yet.
	pub fn new(name: impl Into<String>, fingerprint: impl Into<String>) -> Self {
		Self {
			name: name.into(),
			fingerprint: fingerprint.into(),
			chain: Vec::new(),
			expires: None,
			issuer: String::new(),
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
mod tests {
	use super::*;

	fn request() -> Request {
		let mut request = Request::new("relay-1", Transport::Quic, "/demo/room");
		request.id = "00ff".into();
		request.remote = Some("203.0.113.9:4433".parse().unwrap());
		request.local = Some("[::1]:443".parse().unwrap());
		request.server_name = Some("relay.example".into());
		request.host = Some("relay.example".into());
		request.alpn = Some("moq-lite-05".into());
		request.query = Some("jwt=abc".into());
		request.role = Some(Role::Publisher);
		request.tls = Some(Peer {
			name: "edge0".into(),
			fingerprint: "ab".repeat(32),
			chain: vec!["ab".repeat(32), "cd".repeat(32)],
			expires: Some(Wall::UNIX_EPOCH + Duration::from_secs(4_102_444_800)),
			issuer: "CN=cluster".into(),
		});
		request
	}

	#[test]
	fn webtransport_and_future_transports_deserialize() {
		for (incoming, expected) in [("webtransport", "webtransport"), ("carrier-pigeon", "unknown")] {
			let mut json = serde_json::to_value(request()).unwrap();
			json["transport"] = incoming.into();
			let decoded: Request = serde_json::from_value(json).expect("transport contract accepts future names");
			assert_eq!(decoded.transport.as_str(), expected);
			assert_eq!(serde_json::to_value(decoded).unwrap()["transport"], expected);
		}
	}

	#[test]
	fn malformed_transports_are_refused() {
		for transport in [
			serde_json::Value::Null,
			serde_json::json!(1),
			serde_json::json!({}),
			serde_json::json!([]),
		] {
			let mut json = serde_json::to_value(request()).unwrap();
			json["transport"] = transport;
			assert!(serde_json::from_value::<Request>(json).is_err());
		}
		let mut json = serde_json::to_value(request()).unwrap();
		json.as_object_mut().unwrap().remove("transport");
		assert!(serde_json::from_value::<Request>(json).is_err());
	}

	#[test]
	fn connect_round_trips_flat() {
		let request = request();
		let json = serde_json::to_value(&request).unwrap();
		assert_eq!(json["event"], "connect");
		assert_eq!(json["transport"], "quic");
		assert_eq!(json["role"], "publisher");
		assert_eq!(json["remote"], "203.0.113.9:4433");
		assert_eq!(json["tls"]["expires"], 4_102_444_800_i64);
		assert_eq!(json["tls"]["chain"][1], "cd".repeat(32));
		assert!(json.get("reason").is_none());
		assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
	}

	#[test]
	fn end_carries_its_facts_beside_the_rest() {
		let mut request = request();
		request.event = Event::End {
			auth: None,
			reason: Reason::Session("disconnected".into()),
			duration: Duration::from_millis(1500),
			bytes: Bytes { sent: 10, received: 20 },
		};
		let json = serde_json::to_value(&request).unwrap();
		assert_eq!(json["event"], "end");
		assert_eq!(json["reason"], "disconnected");
		assert_eq!(json["duration"], 1.5);
		assert_eq!(json["bytes"]["sent"], 10);
		assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
	}

	/// An attachment's identity sits beside the rest on the wire, on its attach,
	/// revalidations, and end, and never on the connection's own events.
	#[test]
	fn an_attachment_names_itself_on_every_event() {
		let attachment = || Some("attachment".to_string());
		let reason = Reason::Dropped;
		let (duration, bytes) = (Duration::ZERO, Bytes::default());
		for (event, auth) in [
			(Event::Connect, None),
			(
				Event::Attach {
					auth: "attachment".into(),
				},
				attachment(),
			),
			(Event::Revalidate { auth: attachment() }, attachment()),
			(Event::Revalidate { auth: None }, None),
			(
				Event::End {
					auth: attachment(),
					reason: reason.clone(),
					duration,
					bytes,
				},
				attachment(),
			),
			(
				Event::End {
					auth: None,
					reason: reason.clone(),
					duration,
					bytes,
				},
				None,
			),
		] {
			let mut request = request();
			request.event = event;
			assert_eq!(request.event.auth(), auth.as_deref());
			let json = serde_json::to_value(&request).unwrap();
			assert_eq!(json.get("auth").and_then(|auth| auth.as_str()), auth.as_deref());
			assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
			assert!(format!("{request:?}").contains("attachment") == auth.is_some());
		}
		// An attach without its identity is malformed.
		let mut json = serde_json::to_value(request()).unwrap();
		json["event"] = "attach".into();
		assert!(serde_json::from_value::<Request>(json).is_err());
	}

	/// The exact bytes `js/auth/src/interop.test.ts` parses, so both languages read
	/// one wire shape.
	#[test]
	fn end_serializes_to_the_cross_language_vector() {
		let mut request = Request::new("relay-1", Transport::WebSocket, "/demo/room");
		request.id = "00ff".into();
		request.remote = Some("203.0.113.9:4433".parse().unwrap());
		request.query = Some("jwt=abc".into());
		request.implementation = Some("moq-net-js/0.4.2".into());
		request.relay = Some("moq-relay/0.22.0".into());
		request.event = Event::End {
			auth: None,
			reason: Reason::Expired,
			duration: Duration::from_millis(1500),
			bytes: Bytes { sent: 10, received: 20 },
		};
		assert_eq!(
			serde_json::to_string(&request).unwrap(),
			r#"{"id":"00ff","event":"end","reason":"expired","duration":1.5,"bytes":{"sent":10,"received":20},"node":"relay-1","relay":"moq-relay/0.22.0","transport":"websocket","remote":"203.0.113.9:4433","path":"/demo/room","query":"jwt=abc","implementation":"moq-net-js/0.4.2"}"#
		);

		request.event = Event::End {
			auth: None,
			reason: Reason::Invalid,
			duration: Duration::from_millis(1500),
			bytes: Bytes { sent: 10, received: 20 },
		};
		assert_eq!(
			serde_json::to_string(&request).unwrap(),
			r#"{"id":"00ff","event":"end","reason":"invalid","duration":1.5,"bytes":{"sent":10,"received":20},"node":"relay-1","relay":"moq-relay/0.22.0","transport":"websocket","remote":"203.0.113.9:4433","path":"/demo/room","query":"jwt=abc","implementation":"moq-net-js/0.4.2"}"#
		);
	}

	/// The exact bytes `js/auth/src/contract.test.ts` parses: the value is base64url, so
	/// bytes that are not text survive the JSON unchanged.
	#[test]
	fn a_setup_token_serializes_as_base64url() {
		let mut request = Request::new("relay-1", Transport::Quic, "/demo/room");
		request.id = "00ff".into();
		request.token = Some(Token {
			kind: Token::CAT,
			value: vec![0x00, 0xfb, 0xff],
		});
		let json = serde_json::to_string(&request).unwrap();
		assert_eq!(
			json,
			r#"{"id":"00ff","event":"connect","node":"relay-1","transport":"quic","path":"/demo/room","token":{"kind":1,"value":"APv_"}}"#
		);
		assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

		// `js/auth` refuses the same malformed values.
		for value in ["A", "AB", "APv_A", "AP+/"] {
			let json = format!(r#"{{"kind":0,"value":"{value}"}}"#);
			assert!(serde_json::from_str::<Token>(&json).is_err(), "{value}");
		}
		for value in ["", "AA", "AAA", "AAAA", "AQ", "AAE"] {
			let json = format!(r#"{{"kind":0,"value":"{value}"}}"#);
			assert!(serde_json::from_str::<Token>(&json).is_ok(), "{value}");
		}
	}

	#[test]
	fn gateway_transports_round_trip_on_the_wire() {
		for (transport, text) in [
			(Transport::Rtmp, "rtmp"),
			(Transport::Srt, "srt"),
			(Transport::WebRtc, "webrtc"),
		] {
			let request = Request::new("relay-1", transport, "/room");
			let json = serde_json::to_value(&request).unwrap();
			assert_eq!(json["transport"], text);
			assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
		}
	}

	#[test]
	fn stream_link_transports_keep_their_own_names() {
		for (transport, text) in [(Transport::Tcp, "tcp"), (Transport::Tls, "tls")] {
			let request = Request::new("relay-1", transport, "/room");
			let json = serde_json::to_value(&request).unwrap();
			assert_eq!(json["transport"], text);
			assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
		}
	}

	/// The exact bytes `js/auth/src/contract.test.ts` parses: an embedder's session names
	/// its transport generically and carries the identity that transport verified.
	#[test]
	fn an_embedded_session_carries_its_verified_identity() {
		let mut request = Request::new("relay-1", Transport::Embedded, "/room");
		request.id = "00ff".into();
		request.identity = Some("ed25519:9c41".into());
		let json = serde_json::to_string(&request).unwrap();
		assert_eq!(
			json,
			r#"{"id":"00ff","event":"connect","node":"relay-1","transport":"embedded","path":"/room","identity":"ed25519:9c41"}"#
		);
		assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);
		assert!(format!("{request:?}").contains("ed25519:9c41"));

		// A relay that predates the field sends none.
		let mut json = serde_json::to_value(&request).unwrap();
		json.as_object_mut().unwrap().remove("identity");
		assert_eq!(serde_json::from_value::<Request>(json).unwrap().identity, None);
	}

	#[test]
	fn a_unix_session_has_no_addresses() {
		let request = Request::new("relay-1", Transport::Unix, "");
		let json = serde_json::to_value(&request).unwrap();
		assert!(json.get("remote").is_none());
		assert_eq!(json["transport"], "unix");
		assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
	}

	#[test]
	fn new_mints_a_128_bit_hex_id() {
		let a = Request::new("relay-1", Transport::Quic, "/");
		let b = Request::new("relay-1", Transport::Quic, "/");
		assert_eq!(a.id.len(), 32);
		assert!(a.id.chars().all(|c| c.is_ascii_hexdigit()), "{}", a.id);
		assert_ne!(a.id, b.id);
	}
}
