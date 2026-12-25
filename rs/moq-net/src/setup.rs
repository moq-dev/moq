//! The SETUP exchange and the credential a peer may present in it.
//!
//! Only [`Token`] and [`Role`] are public; the SETUP messages and the extensions a side
//! offers in them are wire internals.

use bytes::Bytes;

use crate::{
	Version,
	coding::{self, Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
	lite,
};

/// The session direction a client advertises in its SETUP (moq-lite-05+).
pub use crate::lite::Role;

/// The request target a client dialing `url` names in its SETUP, over a transport that carries no
/// request URI of its own ([`Address::Setup`](crate::transport::Address::Setup)): the URL's path,
/// plus `?` and the query when there is one (draft-ietf-moq-transport-22, section 9.1.2).
///
/// A `unix://` URL names its target in its `?path=` query, since its path is the socket file.
/// `None` when the target is empty, which means the server's default path: a peer on published
/// lite-05 rejects an empty value outright.
#[cfg(feature = "async")]
pub fn target(url: &url::Url) -> Option<String> {
	let target = match url.scheme() {
		// One form-encoded value, so a target with its own `?query` arrives percent-encoded.
		"unix" => {
			let mut target = url.query_pairs().find(|(k, _)| k == "path")?.1.into_owned();
			if !target.is_empty() && !target.starts_with('/') {
				target.insert(0, '/');
			}
			target
		}
		// A trailing `?` parses as an empty query, which is not a query: appending it
		// would spell one target two ways.
		_ => match url.query().filter(|query| !query.is_empty()) {
			Some(query) => format!("{}?{}", url.path(), query),
			None => url.path().to_owned(),
		},
	};

	(!target.is_empty()).then(|| lite::encode_target(target))
}

// SETUP only carries negotiation parameters. Bound it independently of control messages.
pub(crate) const MAX_SETUP_SIZE: usize = u16::MAX as usize;

const CLIENT_SETUP: u8 = 0x20;
const SERVER_SETUP: u8 = 0x21;

/// The moq-transport SETUP message type (varint 0x2F00).
pub(crate) const SETUP: u64 = 0x2F00;

/// Decode a SETUP Implementation value, refusing one that is not UTF-8.
pub(crate) fn decode_implementation(bytes: Option<&[u8]>) -> Result<Option<String>, crate::DecodeError> {
	bytes
		.map(|bytes| {
			std::str::from_utf8(bytes)
				.map(str::to_owned)
				.map_err(|_| crate::DecodeError::InvalidValue)
		})
		.transpose()
}

/// The implementation the peer advertised in SETUP, published once that SETUP is read.
///
/// `None` until then. The protocol holds a clone for the life of its driver, so a
/// dropped driver closes the channel; `Session::peer_implementation` also watches the
/// session's end, for a finished driver the caller keeps.
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
#[derive(Clone, Default)]
pub(crate) struct PeerImplementation(kio::Producer<Option<Option<String>>>);

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl PeerImplementation {
	/// A slot for a SETUP read before the session started, or a version that carries none.
	pub fn known(value: Option<String>) -> Self {
		Self(kio::Producer::new(Some(value)))
	}

	/// Record what the peer's SETUP advertised. The first SETUP wins.
	pub fn set(&self, value: Option<String>) {
		if let Ok(mut slot) = self.0.write()
			&& slot.is_none()
		{
			*slot = Some(value);
		}
	}

	pub(crate) fn consume(&self) -> kio::Consumer<Option<Option<String>>> {
		self.0.consume()
	}
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
/// Our Implementation value to send, or `None` when the caller configured it empty.
pub(crate) fn implementation(value: &str) -> Option<String> {
	(!value.is_empty()).then(|| value.to_owned())
}

/// The SETUP extensions this side offers.
///
/// Not public: every session offers Solicit, and only moq-relay offers `ietf`, through
/// `Client::with_ietf` and `Server::with_ietf` behind the private `_relay` feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Extensions {
	/// The MoQ Solicit extension: the peer answers our SUBSCRIBE_NAMESPACE rather than
	/// announcing unasked (moq-transport only). Off only in tests acting as a peer without it.
	pub solicit: bool,
	/// The MoQ IETF extension, off by default: a moq-lite 07 hop between relays carries the
	/// moq-transport object state a relay preserves, such as Object IDs and properties.
	pub ietf: bool,
}

impl Default for Extensions {
	fn default() -> Self {
		Self {
			solicit: true,
			ietf: false,
		}
	}
}

/// A connection credential presented in SETUP: moq-transport's `AUTHORIZATION TOKEN`
/// option, or moq-lite-07's Token parameter.
///
/// The transport never reads the bytes; verifying them is the application's job.
#[derive(Clone, PartialEq, Eq)]
pub struct Token {
	/// The wire Token Type, naming how [`value`](Self::value) is encoded.
	pub kind: u64,
	/// The token itself.
	pub value: Vec<u8>,
}

impl Token {
	/// Token Type 0: a format the endpoints agreed on out of band, such as a JWT.
	pub const OUT_OF_BAND: u64 = 0x0;
}

// SETUP and handshakes are logged with `Debug`, so the credential shows only its type and length.
impl std::fmt::Debug for Token {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Token(kind={}, <{} bytes>)", self.kind, self.value.len())
	}
}

/// The unified SETUP message, with the same encoding for both client and server.
#[derive(Clone)]
pub(crate) struct Setup {
	pub parameters: Bytes,
}

impl std::fmt::Debug for Setup {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// Opaque parameters can contain credentials, even before we recognize an option.
		f.debug_struct("Setup")
			.field("parameters_len", &self.parameters.len())
			.finish()
	}
}

impl Encode<Version> for Setup {
	fn encode(&self, w: &mut Encoder<'_>, v: Version) -> Result<(), EncodeError> {
		w.control = Some(crate::stats::Message::Session);
		if v.is_lite() {
			return Err(EncodeError::Version);
		}
		w.varint(SETUP)?;
		// Draft-23 (section 9) makes every Message Length a varint, SETUP's included.
		let prefix = match varint_length(v) {
			true => w.prefix_varint(),
			false => w.prefix_u16(),
		};
		w.slice(&self.parameters);
		fill_body(w, prefix)
	}
}

impl<'a> Decode<'a, Version> for Setup {
	fn decode(r: &mut Decoder<'a>, v: Version) -> Result<Self, DecodeError> {
		r.control = Some(crate::stats::Message::Session);
		if v.is_lite() {
			return Err(DecodeError::Version);
		}
		let kind = r.varint()?;
		if kind != SETUP {
			return Err(DecodeError::InvalidValue);
		}
		let size = match varint_length(v) {
			true => {
				// Until the peer's SETUP is read the limit is the default 65535
				// (draft-23 section 9.1.8), SETUP itself included.
				let size = r.varint()?;
				match usize::try_from(size) {
					Ok(size) if size <= MAX_SETUP_SIZE => size,
					_ => {
						return Err(DecodeError::MessageTooLarge {
							size: usize::try_from(size).unwrap_or(usize::MAX),
							max: MAX_SETUP_SIZE,
						});
					}
				}
			}
			false => r.u16()? as usize,
		};
		let parameters = Bytes::copy_from_slice(r.slice(size)?);
		Ok(Self { parameters })
	}
}

/// Whether `v` writes the moq-transport SETUP's Message Length as a varint (draft-23).
fn varint_length(v: Version) -> bool {
	matches!(v.0, crate::Draft::Ietf(ietf) if ietf.varint_length())
}

/// Whether `v` encodes the `moql` bidi SETUP exchange: moq-lite 01/02, whose draft-14 framing
/// and QUIC varints it keeps whichever moq-lite version it negotiates.
fn framed(v: Version) -> bool {
	matches!(v.0, crate::Draft::Lite(lite::Version::Lite01 | lite::Version::Lite02))
}

/// The client half of the `moql` bidi SETUP exchange, offering moq-lite versions.
///
/// The framing is moq-transport draft-14's CLIENT_SETUP, which moq-lite borrowed: a
/// u16 size, the offered versions, then parameters.
#[derive(Clone)]
pub(crate) struct Client {
	/// The list of supported versions in preferred order.
	pub versions: coding::Versions,

	/// Parameters, unparsed: moq-lite defines none here, so neither side reads them.
	pub parameters: Bytes,
}

impl std::fmt::Debug for Client {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Client")
			.field("versions", &self.versions)
			.field("parameters_len", &self.parameters.len())
			.finish()
	}
}

impl Client {
	/// The moq-lite version a server answers with: the first one offered that `supported` holds.
	#[cfg_attr(not(any(test, feature = "async")), expect(dead_code, reason = "async-only"))]
	pub(crate) fn select(&self, supported: &crate::Versions) -> Result<lite::Version, crate::Error> {
		let version = self
			.versions
			.iter()
			.flat_map(|v| Version::try_from(*v).ok())
			.find(|v| supported.contains(v));
		match version {
			Some(Version(crate::Draft::Lite(version))) => Ok(version),
			_ => {
				// The client only learns that the session closed, so this is the one place
				// that can name both sides of the mismatch.
				let offered: Vec<String> = self
					.versions
					.iter()
					.map(|v| Version::try_from(*v).map_or_else(|_| format!("{v:?}"), |v| v.to_string()))
					.collect();
				let accepted: Vec<String> = supported.iter().map(ToString::to_string).collect();
				tracing::warn!(?offered, ?accepted, "client shares no MoQ version with this server");
				Err(crate::Error::Version)
			}
		}
	}
}

impl<'a> Decode<'a, Version> for Client {
	fn decode(r: &mut Decoder<'a>, v: Version) -> Result<Self, DecodeError> {
		r.control = Some(crate::stats::Message::Session);
		if !framed(v) {
			return Err(DecodeError::Version);
		}
		let kind = r.u8()?;
		if kind != CLIENT_SETUP {
			return Err(DecodeError::InvalidValue);
		}

		let size = r.u16()? as usize;
		let mut msg = r.sub(size)?;
		let versions = coding::Versions::decode(&mut msg, v).map_err(DecodeError::complete)?;

		Ok(Self {
			versions,
			parameters: Bytes::copy_from_slice(msg.rest()),
		})
	}
}

impl Encode<Version> for Client {
	fn encode(&self, w: &mut Encoder<'_>, v: Version) -> Result<(), EncodeError> {
		w.control = Some(crate::stats::Message::Session);
		if !framed(v) {
			return Err(EncodeError::Version);
		}
		w.u8(CLIENT_SETUP);
		let prefix = w.prefix_u16();
		self.versions.encode(w, v)?;
		w.slice(&self.parameters);
		fill_body(w, prefix)
	}
}

/// Size a SETUP body, refusing one our own receiver would refuse.
fn fill_body(w: &mut Encoder<'_>, prefix: coding::Prefix) -> Result<(), EncodeError> {
	if w.since(&prefix) > MAX_SETUP_SIZE {
		w.discard(prefix);
		return Err(EncodeError::TooLarge);
	}
	w.fill(prefix)
}

/// The server half of the `moql` bidi SETUP exchange, selecting a moq-lite version.
///
/// The framing is moq-transport draft-14's SERVER_SETUP: a u16 size, the selected version,
/// then parameters.
#[derive(Clone)]
pub(crate) struct Server {
	/// The selected version.
	pub version: coding::Version,

	/// Parameters, unparsed: moq-lite defines none here, so neither side reads them.
	pub parameters: Bytes,
}

impl std::fmt::Debug for Server {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Server")
			.field("version", &self.version)
			.field("parameters_len", &self.parameters.len())
			.finish()
	}
}

impl Encode<Version> for Server {
	fn encode(&self, w: &mut Encoder<'_>, v: Version) -> Result<(), EncodeError> {
		w.control = Some(crate::stats::Message::Session);
		if !framed(v) {
			return Err(EncodeError::Version);
		}
		w.u8(SERVER_SETUP);
		let prefix = w.prefix_u16();
		self.version.encode(w, v)?;
		w.slice(&self.parameters);
		fill_body(w, prefix)
	}
}

impl<'a> Decode<'a, Version> for Server {
	fn decode(r: &mut Decoder<'a>, v: Version) -> Result<Self, DecodeError> {
		r.control = Some(crate::stats::Message::Session);
		if !framed(v) {
			return Err(DecodeError::Version);
		}
		let kind = r.u8()?;
		if kind != SERVER_SETUP {
			return Err(DecodeError::InvalidValue);
		}

		let size = r.u16()? as usize;
		let mut msg = r.sub(size)?;
		let version = coding::Version::decode(&mut msg, v).map_err(DecodeError::complete)?;

		Ok(Self {
			version,
			parameters: Bytes::copy_from_slice(msg.rest()),
		})
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
