use std::{
	io, str,
	sync::{Arc, Mutex, OnceLock, PoisonError},
};

use bytes::BytesMut;
use rind::aead;
use rustls::{
	self,
	client::danger::ServerCertVerifier,
	pki_types::{CertificateDer, PrivateKeyDer, ServerName},
	quic::{Connection, HeaderProtectionKey, KeyChange, PacketKey, Secrets, Space, Suite, Version},
};

use crate::{
	ConnectionId, Side, TransportError, TransportErrorCode,
	crypto::{self, CryptoError, HandshakeData, HeaderKey, KeyPair, Keys},
	endpoint::ConnectError,
	packet::SpaceId,
	path,
	transport_parameters::TransportParameters,
};

impl From<Side> for rustls::Side {
	fn from(s: Side) -> Self {
		match s {
			Side::Client => Self::Client,
			Side::Server => Self::Server,
		}
	}
}

/// A rustls TLS session
pub(crate) struct TlsSession {
	version: Version,
	next_secrets: Option<Secrets>,
	initial: Suite,
	state: Tls,
}

/// Whether rustls still runs the session.
enum Tls {
	/// rustls drives the handshake, and on a client stays to read session tickets after it.
	Live {
		/// Boxed, so a confirmed session is not as large as rustls' own state.
		inner: Box<Connection>,
		got_handshake_data: bool,
	},
	/// A confirmed server's outcome, kept after rustls and its handshake buffers are freed: a
	/// QUIC client sends nothing after its Finished. The TLS exporter secret goes with rustls,
	/// so anything bound to it must be derived before this state.
	Confirmed {
		handshake: HandshakeData,
		peer: Option<Vec<CertificateDer<'static>>>,
	},
}

impl TlsSession {
	fn new(version: Version, inner: Connection, initial: Suite) -> Self {
		Self {
			version,
			next_secrets: None,
			initial,
			state: Tls::Live {
				inner: Box::new(inner),
				got_handshake_data: false,
			},
		}
	}
}

/// What `inner` negotiated: its ALPN and, on a server, the client's SNI.
fn negotiated(inner: &Connection) -> HandshakeData {
	HandshakeData {
		alpn: inner.alpn_protocol().map(|x| x.into()),
		server_name: match inner {
			Connection::Client(_) => None,
			Connection::Server(session) => session.server_name().map(|x| x.into()),
		},
	}
}

impl crypto::Session for TlsSession {
	fn initial_keys(&self, dst_cid: ConnectionId, side: Side) -> Keys {
		initial_keys(self.version, dst_cid, side, &self.initial)
	}

	fn handshake_data(&self) -> Option<HandshakeData> {
		match &self.state {
			Tls::Live {
				got_handshake_data: false,
				..
			} => None,
			Tls::Live { inner, .. } => Some(negotiated(inner)),
			Tls::Confirmed { handshake, .. } => Some(handshake.clone()),
		}
	}

	fn peer_identity(&self) -> Option<Vec<CertificateDer<'static>>> {
		match &self.state {
			Tls::Live { inner, .. } => Some(inner.peer_certificates()?.to_vec()),
			Tls::Confirmed { peer, .. } => peer.clone(),
		}
	}

	fn is_handshaking(&self) -> bool {
		match &self.state {
			Tls::Live { inner, .. } => inner.is_handshaking(),
			Tls::Confirmed { .. } => false,
		}
	}

	fn read_handshake(&mut self, space: SpaceId, buf: &[u8]) -> Result<bool, TransportError> {
		let Tls::Live {
			inner,
			got_handshake_data,
		} = &mut self.state
		else {
			// What rustls answers any message a client sends after its Finished.
			return Err(TransportError::new(
				TransportErrorCode::crypto(rustls::AlertDescription::UnexpectedMessage.into()),
				"TLS message after the handshake".into(),
			));
		};
		let space = match space {
			SpaceId::Initial => Space::Initial,
			SpaceId::Handshake => Space::Handshake,
			SpaceId::Data => Space::ApplicationData,
		};
		// rustls refuses a handshake message split across spaces, which RFC 9001 section 4.1.3 forbids.
		inner.read_hs_in_space(buf, space).map_err(|e| {
			if let Some(alert) = inner.alert() {
				TransportError {
					code: TransportErrorCode::crypto(alert.into()),
					frame: None,
					reason: e.to_string(),
					crypto: Some(Arc::new(e)),
				}
			} else {
				TransportError::PROTOCOL_VIOLATION(format!("TLS error: {e}"))
			}
		})?;
		if !*got_handshake_data {
			// Hack around the lack of an explicit signal from rustls to reflect ClientHello being
			// ready on incoming connections, or ALPN negotiation completing on outgoing
			// connections.
			let have_server_name = match inner.as_ref() {
				Connection::Client(_) => false,
				Connection::Server(session) => session.server_name().is_some(),
			};
			// After a HelloRetryRequest the server knows the name, but picks the protocol only from
			// the client's second ClientHello. When no protocol is negotiated, a retried
			// handshake's data waits until the handshake completes.
			let retried = inner.handshake_kind() == Some(rustls::HandshakeKind::FullWithHelloRetryRequest);
			if inner.alpn_protocol().is_some() || (have_server_name && !retried) || !inner.is_handshaking() {
				*got_handshake_data = true;
				return Ok(true);
			}
		}
		Ok(false)
	}

	fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
		let Tls::Live { inner, .. } = &self.state else {
			// Read during the handshake only, so a confirmed session no longer holds them.
			return Ok(None);
		};
		let side = match inner.as_ref() {
			Connection::Client(_) => Side::Client,
			Connection::Server(_) => Side::Server,
		};
		match inner.quic_transport_parameters() {
			None => Ok(None),
			Some(buf) => match TransportParameters::read(side, &mut io::Cursor::new(buf)) {
				Ok(params) => Ok(Some(params)),
				Err(e) => Err(e.into()),
			},
		}
	}

	fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
		let Tls::Live { inner, .. } = &mut self.state else {
			return None;
		};
		let keys = match inner.write_hs(buf)? {
			KeyChange::Handshake { keys } => keys,
			KeyChange::OneRtt { keys, next } => {
				self.next_secrets = Some(next);
				keys
			}
		};

		Some(Keys {
			header: KeyPair {
				local: Box::new(keys.local.header),
				remote: Box::new(keys.remote.header),
			},
			packet: KeyPair {
				local: Box::new(keys.local.packet),
				remote: Box::new(keys.remote.packet),
			},
		})
	}

	fn confirmed(&mut self) {
		// A client stays live to read the session tickets a server may send at any time.
		let Tls::Live { inner, .. } = &self.state else {
			return;
		};
		if !matches!(**inner, Connection::Server(_)) {
			return;
		}
		debug_assert!(!inner.is_handshaking(), "confirmed before the handshake completed");
		self.state = Tls::Confirmed {
			handshake: negotiated(inner),
			peer: inner.peer_certificates().map(<[_]>::to_vec),
		};
	}

	fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
		let secrets = self.next_secrets.as_mut()?;
		let keys = secrets.next_packet_keys();
		Some(KeyPair {
			local: Box::new(keys.local),
			remote: Box::new(keys.remote),
		})
	}

	// The Retry tag stays on rind: rustls builds no AES-128 key from outside the crate, and its key
	// and nonce are RFC 9001's published constants, so it guards against corruption, not secrecy.
	fn is_valid_retry(&self, orig_dst_cid: ConnectionId, header: &[u8], payload: &[u8]) -> bool {
		let Some(tag_start) = payload.len().checked_sub(16) else {
			return false;
		};

		let mut pseudo_packet = Vec::with_capacity(header.len() + payload.len() + orig_dst_cid.len() + 1);
		pseudo_packet.push(orig_dst_cid.len() as u8);
		pseudo_packet.extend_from_slice(&orig_dst_cid);
		pseudo_packet.extend_from_slice(header);
		let tag_start = tag_start + pseudo_packet.len();
		pseudo_packet.extend_from_slice(payload);

		let (nonce, key) = match self.version {
			Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
			_ => unreachable!(),
		};

		let nonce = aead::Nonce::assume_unique_for_key(nonce);
		let key = aead::Key::new(&aead::AES_128_GCM, &key).unwrap();

		let (aad, tag) = pseudo_packet.split_at_mut(tag_start);
		key.open_in_place(nonce, aad, tag).is_ok()
	}
}

const RETRY_INTEGRITY_KEY_V1: [u8; 16] = [
	0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_INTEGRITY_NONCE_V1: [u8; 12] = [0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb];

impl HeaderKey for Box<dyn HeaderProtectionKey> {
	fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
		let (header, sample) = packet.split_at_mut(pn_offset + 4);
		let (first, rest) = header.split_at_mut(1);
		let pn_end = Ord::min(pn_offset + 3, rest.len());
		self.decrypt_in_place(
			&sample[..self.sample_size()],
			&mut first[0],
			&mut rest[pn_offset - 1..pn_end],
		)
		.unwrap();
	}

	fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
		let (header, sample) = packet.split_at_mut(pn_offset + 4);
		let (first, rest) = header.split_at_mut(1);
		let pn_end = Ord::min(pn_offset + 3, rest.len());
		self.encrypt_in_place(
			&sample[..self.sample_size()],
			&mut first[0],
			&mut rest[pn_offset - 1..pn_end],
		)
		.unwrap();
	}

	fn sample_size(&self) -> usize {
		self.sample_len()
	}
}

/// A rustls client config made safe for QUIC: early data stays off, while the config's
/// resumption cache still enables resumed 1-RTT handshakes.
pub(crate) struct QuicClientConfig {
	pub(crate) inner: Arc<rustls::ClientConfig>,
	initial: Option<Suite>,
	/// The provider's answer to `multipath`, the first time it is asked, so building a config
	/// derives no keys; each suite is probed once for every config ([`probed_suite`])
	multipath: OnceLock<bool>,
}

impl QuicClientConfig {
	/// Wraps a caller's config, copying it only if it enabled early data.
	pub(crate) fn new(mut inner: Arc<rustls::ClientConfig>) -> Self {
		if inner.enable_early_data {
			Arc::make_mut(&mut inner).enable_early_data = false;
		}
		let initial = initial_suite(inner.crypto_provider());
		Self {
			inner,
			initial,
			multipath: OnceLock::new(),
		}
	}

	/// A TLS 1.3 config on `provider` that verifies the server with `verifier`.
	pub(crate) fn inner(
		provider: Arc<rustls::crypto::CryptoProvider>,
		verifier: Arc<dyn ServerCertVerifier>,
	) -> Result<rustls::ClientConfig, rustls::Error> {
		Ok(rustls::ClientConfig::builder_with_provider(provider)
			.with_protocol_versions(&[&rustls::version::TLS13])?
			.dangerous()
			.with_custom_certificate_verifier(verifier)
			.with_no_client_auth())
	}
}

impl crypto::ClientConfig for QuicClientConfig {
	fn provider(&self) -> Option<&Arc<rustls::crypto::CryptoProvider>> {
		Some(self.inner.crypto_provider())
	}

	fn start_session(
		self: Arc<Self>,
		version: crate::Version,
		server_name: &str,
		params: &TransportParameters,
	) -> Result<Box<dyn crypto::Session>, ConnectError> {
		let version = rustls_version(version);
		let initial = self.initial.ok_or_else(|| ConnectError::Tls(no_initial_suite()))?;
		let server_name = ServerName::try_from(server_name)
			.map_err(|_| ConnectError::InvalidServerName(server_name.into()))?
			.to_owned();
		let inner = rustls::quic::ClientConnection::new(self.inner.clone(), version, server_name, to_vec(params))
			.map_err(ConnectError::Tls)?;
		Ok(Box::new(TlsSession::new(version, Connection::Client(inner), initial)))
	}

	fn multipath(&self) -> bool {
		probed(&self.multipath, self.inner.crypto_provider())
	}
}

/// A rustls server config made safe for QUIC: early data stays off, while session tickets
/// still enable resumed 1-RTT handshakes.
pub(crate) struct QuicServerConfig {
	pub(crate) inner: Arc<rustls::ServerConfig>,
	initial: Option<Suite>,
	/// The provider's answer to `multipath`, the first time it is asked, so building a config
	/// derives no keys; each suite is probed once for every config ([`probed_suite`])
	multipath: OnceLock<bool>,
}

impl QuicServerConfig {
	/// Wraps a caller's config, copying it only if it accepted early data.
	pub(crate) fn new(mut inner: Arc<rustls::ServerConfig>) -> Self {
		if inner.max_early_data_size != 0 {
			Arc::make_mut(&mut inner).max_early_data_size = 0;
		}
		let initial = initial_suite(inner.crypto_provider());
		Self {
			inner,
			initial,
			multipath: OnceLock::new(),
		}
	}

	/// A TLS 1.3 config on the process's provider that presents `cert_chain`.
	pub(crate) fn inner(
		cert_chain: Vec<CertificateDer<'static>>,
		key: PrivateKeyDer<'static>,
	) -> Result<rustls::ServerConfig, rustls::Error> {
		rustls::ServerConfig::builder_with_provider(moq_crypto::provider::provider())
			.with_protocol_versions(&[&rustls::version::TLS13])?
			.with_no_client_auth()
			.with_single_cert(cert_chain, key)
	}
}

impl crypto::ServerConfig for QuicServerConfig {
	fn provider(&self) -> Option<&Arc<rustls::crypto::CryptoProvider>> {
		Some(self.inner.crypto_provider())
	}

	fn start_session(
		self: Arc<Self>,
		version: crate::Version,
		params: &TransportParameters,
	) -> Result<Box<dyn crypto::Session>, TransportError> {
		let version = rustls_version(version);
		// The endpoint never starts a session when `initial_keys` found no suite.
		let initial = self.initial.expect("Initial keys came from this config's suite");
		// Only a config that cannot do QUIC at all (no TLS 1.3) fails here.
		let inner = rustls::quic::ServerConnection::new(self.inner.clone(), version, to_vec(params)).map_err(|e| {
			TransportError {
				code: TransportErrorCode::INTERNAL_ERROR,
				frame: None,
				reason: format!("TLS config: {e}"),
				crypto: Some(Arc::new(e)),
			}
		})?;
		Ok(Box::new(TlsSession::new(version, Connection::Server(inner), initial)))
	}

	fn multipath(&self) -> bool {
		probed(&self.multipath, self.inner.crypto_provider())
	}

	fn initial_keys(&self, version: crate::Version, dst_cid: ConnectionId) -> Option<Keys> {
		Some(initial_keys(
			rustls_version(version),
			dst_cid,
			Side::Server,
			self.initial.as_ref()?,
		))
	}

	fn retry_tag(&self, version: crate::Version, orig_dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
		let (nonce, key) = match rustls_version(version) {
			Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
			_ => unreachable!(),
		};

		let mut pseudo_packet = Vec::with_capacity(packet.len() + orig_dst_cid.len() + 1);
		pseudo_packet.push(orig_dst_cid.len() as u8);
		pseudo_packet.extend_from_slice(&orig_dst_cid);
		pseudo_packet.extend_from_slice(packet);

		let nonce = aead::Nonce::assume_unique_for_key(nonce);
		let key = aead::Key::new(&aead::AES_128_GCM, &key).unwrap();

		let tag = key.seal_in_place_separate_tag(nonce, &pseudo_packet, &mut []).unwrap();
		let mut result = [0; 16];
		result.copy_from_slice(tag.as_ref());
		result
	}
}

/// The suite that protects Initial packets, which RFC 9001 fixes as AES-128-GCM-SHA256.
///
/// Taken from the config's own provider, so a restricted provider (such as a FIPS module)
/// protects Initial packets too. `None` when the provider lacks the suite: the config then
/// fails each connection rather than borrowing another provider's.
pub(crate) fn initial_suite(provider: &rustls::crypto::CryptoProvider) -> Option<Suite> {
	provider
		.cipher_suites
		.iter()
		.find(|suite| suite.suite() == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256)?
		.tls13()?
		.quic_suite()
}

/// `provider`'s answer to [`multipath`], probed the first time `answer` is asked
fn probed(answer: &OnceLock<bool>, provider: &rustls::crypto::CryptoProvider) -> bool {
	*answer.get_or_init(|| multipath(provider))
}

/// Whether every QUIC suite `provider` offers seals and opens packets on a path other than 0, as
/// RFC 10069 section 2.4's nonce needs.
///
/// rustls refuses both by default and leaves them to each provider, which may implement either
/// alone or answer only path 0, so this seals and opens on path 1, and requires path 0's seal to be
/// refused there. That refusal catches a per-path open that checks no tag or ignores the path,
/// which would accept forged packets, and a per-path seal that ignores the path, which seals path
/// 0's bytes and would reuse each nonce on every path. Suites without QUIC keys are skipped: rustls
/// never negotiates them on a QUIC connection.
#[cold]
fn multipath(provider: &rustls::crypto::CryptoProvider) -> bool {
	let mut suites = provider
		.cipher_suites
		.iter()
		.filter_map(|suite| suite.tls13()?.quic_suite())
		.peekable();
	suites.peek().is_some() && suites.all(|suite| probed_suite(&suite))
}

/// Each TLS 1.3 suite's answer to [`seals_per_path`], by the suite's address
///
/// A suite is a `'static` value, never freed, so its address names it alone for the life of the
/// process, and every config of every provider offering it shares the one probe. Each entry is a
/// suite some provider offers, so the list grows only as suites are built.
static SUITES: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());

/// [`seals_per_path`] for `suite`, probed the first time any config asks
fn probed_suite(suite: &Suite) -> bool {
	let address = std::ptr::from_ref(suite.suite).addr();
	let held = |suites: &[(usize, bool)]| suites.iter().find(|(at, _)| *at == address).map(|(_, answer)| *answer);
	if let Some(answer) = held(&SUITES.lock().unwrap_or_else(PoisonError::into_inner)) {
		return answer;
	}
	// Probed with the lock released, as it runs the provider's code: two configs probing one suite
	// at once each derive the same answer, and the first one kept stands
	let answer = seals_per_path(suite);
	let mut suites = SUITES.lock().unwrap_or_else(PoisonError::into_inner);
	held(&suites).unwrap_or_else(|| {
		suites.push((address, answer));
		answer
	})
}

/// Whether a key of `suite` seals on path 1, opens that on path 1, and refuses path 0's seal there:
/// every key of a suite shares its algorithm, so one key answers for them all.
fn seals_per_path(suite: &Suite) -> bool {
	const PATH: u32 = 1;
	const PACKET: u64 = 0;
	let key = suite.keys(&[0; 8], rustls::Side::Client, Version::V1).local.packet;
	let Ok(tag) = key.encrypt_in_place_for_path(PATH, PACKET, &[], &mut []) else {
		return false;
	};
	let Ok(zero) = key.encrypt_in_place(PACKET, &[], &mut []) else {
		return false;
	};
	// An empty payload seals to its tag alone, and opens to nothing.
	let mut sealed = tag.as_ref().to_vec();
	let mut forged = zero.as_ref().to_vec();
	key.decrypt_in_place_for_path(PATH, PACKET, &[], &mut sealed)
		.is_ok_and(<[u8]>::is_empty)
		&& key.decrypt_in_place_for_path(PATH, PACKET, &[], &mut forged).is_err()
}

fn no_initial_suite() -> rustls::Error {
	rustls::Error::General("the provider lacks TLS13_AES_128_GCM_SHA256, which QUIC Initial packets need".into())
}

fn to_vec(params: &TransportParameters) -> Vec<u8> {
	let mut bytes = Vec::new();
	params.write(&mut bytes);
	bytes
}

pub(crate) fn initial_keys(version: Version, dst_cid: ConnectionId, side: Side, suite: &Suite) -> Keys {
	let keys = suite.keys(&dst_cid, side.into(), version);
	Keys {
		header: KeyPair {
			local: Box::new(keys.local.header),
			remote: Box::new(keys.remote.header),
		},
		packet: KeyPair {
			local: Box::new(keys.local.packet),
			remote: Box::new(keys.remote.packet),
		},
	}
}

// Path 0's RFC 10069 nonce is RFC 9001's, so it takes the single-path methods every provider
// implements; only another path asks for the per-path ones, which rustls refuses by default.
// Those calls stay out of line and cold, so path 0 falls straight through to the single-path
// call.
impl crypto::PacketKey for Box<dyn PacketKey> {
	fn encrypt(&self, path: path::Id, packet: u64, buf: &mut [u8], header_len: usize) {
		let (header, payload_tag) = buf.split_at_mut(header_len);
		let (payload, tag_storage) = payload_tag.split_at_mut(payload_tag.len() - self.tag_len());
		let tag = match path {
			path::Id::ZERO => self.encrypt_in_place(packet, &*header, payload),
			path => seal_on_path(&**self, path, packet, header, payload),
		}
		// A payload never outgrows the AEAD, and only a provider whose multipath probe passed is
		// asked to seal on another path.
		.expect("the provider sealed the packet");
		tag_storage.copy_from_slice(tag.as_ref());
	}

	fn decrypt(&self, path: path::Id, packet: u64, header: &[u8], payload: &mut BytesMut) -> Result<(), CryptoError> {
		let plain = match path {
			path::Id::ZERO => self.decrypt_in_place(packet, header, payload.as_mut()),
			path => open_on_path(&**self, path, packet, header, payload.as_mut()),
		}
		.map_err(|_| CryptoError)?;
		let plain_len = plain.len();
		payload.truncate(plain_len);
		Ok(())
	}

	fn tag_len(&self) -> usize {
		(**self).tag_len()
	}

	fn confidentiality_limit(&self) -> u64 {
		(**self).confidentiality_limit()
	}

	fn integrity_limit(&self) -> u64 {
		(**self).integrity_limit()
	}
}

/// Seals on a path other than 0, which only a connection that negotiated multipath has
#[cold]
#[inline(never)]
fn seal_on_path(
	key: &dyn PacketKey,
	path: path::Id,
	packet: u64,
	header: &[u8],
	payload: &mut [u8],
) -> Result<rustls::quic::Tag, rustls::Error> {
	key.encrypt_in_place_for_path(path.0, packet, header, payload)
}

/// Opens on a path other than 0, which only a connection that negotiated multipath has
#[cold]
#[inline(never)]
fn open_on_path<'a>(
	key: &dyn PacketKey,
	path: path::Id,
	packet: u64,
	header: &[u8],
	payload: &'a mut [u8],
) -> Result<&'a [u8], rustls::Error> {
	key.decrypt_in_place_for_path(path.0, packet, header, payload)
}

fn rustls_version(version: crate::Version) -> Version {
	match version {
		crate::Version::V1 => Version::V1,
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{
		LazyLock,
		atomic::{AtomicUsize, Ordering},
	};

	use proptest::prelude::*;
	use rustls::{
		CipherSuite, SupportedCipherSuite, Tls13CipherSuite,
		crypto::{
			CipherSuiteCommon, CryptoProvider,
			cipher::{AeadKey, Iv, Nonce},
		},
		quic::Tag,
	};

	use super::*;

	/// A self-signed certificate for `localhost`.
	fn identity() -> rcgen::CertifiedKey<rind_rcgen::KeyPair> {
		(|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap()
	}

	fn handshake(
		client: Arc<rustls::ClientConfig>,
		server: Arc<rustls::ServerConfig>,
	) -> (rustls::HandshakeKind, bool, bool) {
		let mut client = rustls::quic::ClientConnection::new(
			client,
			Version::V1,
			ServerName::try_from("localhost").unwrap(),
			Vec::new(),
		)
		.unwrap();
		let mut server = rustls::quic::ServerConnection::new(server, Version::V1, Vec::new()).unwrap();
		let early_keys = client.zero_rtt_keys().is_some();
		// Each side's flight goes in the space it wrote it in; a key change applies to the next.
		let advance = |space, change| match change {
			None => space,
			Some(KeyChange::Handshake { .. }) => Space::Handshake,
			Some(KeyChange::OneRtt { .. }) => Space::ApplicationData,
		};
		let (mut client_space, mut server_space) = (Space::Initial, Space::Initial);
		loop {
			let mut to_server = Vec::new();
			let change = client.write_hs(&mut to_server);
			if !to_server.is_empty() {
				server.read_hs_in_space(&to_server, client_space).unwrap();
			}
			client_space = advance(client_space, change);
			let mut to_client = Vec::new();
			let change = server.write_hs(&mut to_client);
			if !to_client.is_empty() {
				client.read_hs_in_space(&to_client, server_space).unwrap();
			}
			server_space = advance(server_space, change);
			if to_server.is_empty() && to_client.is_empty() {
				break;
			}
		}
		assert!(!client.is_handshaking());
		assert!(!server.is_handshaking());
		(
			client.handshake_kind().unwrap(),
			early_keys,
			client.is_early_data_accepted(),
		)
	}

	/// A ticket issued with early data still resumes once the wrappers disable it, and a
	/// caller's shared configs retain their original policy.
	#[test]
	fn supplied_configs_reject_early_data_and_keep_resumption() {
		let identity = identity();
		let cert = identity.cert.der().clone();
		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert.clone()).unwrap();
		let mut client = rustls::ClientConfig::builder_with_provider(moq_crypto::provider::provider())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		client.enable_early_data = true;
		let mut server = QuicServerConfig::inner(
			vec![cert],
			PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into()),
		)
		.unwrap();
		server.max_early_data_size = u32::MAX;
		let client = Arc::new(client);
		let server = Arc::new(server);
		assert_eq!(
			handshake(client.clone(), server.clone()),
			(rustls::HandshakeKind::Full, false, false)
		);
		let wrapped_server = QuicServerConfig::new(server.clone());
		assert_eq!(server.max_early_data_size, u32::MAX);
		// A third-party client holds an older ticket and really offers early data.
		assert_eq!(
			handshake(client.clone(), wrapped_server.inner.clone()),
			(rustls::HandshakeKind::Resumed, true, false)
		);
		let wrapped_client = QuicClientConfig::new(client.clone());
		assert!(client.enable_early_data);
		assert_eq!(
			handshake(wrapped_client.inner, wrapped_server.inner),
			(rustls::HandshakeKind::Resumed, false, false)
		);
	}

	/// A ClientHello split across packet number spaces is refused with TLS's unexpected-message
	/// alert, as RFC 9001 section 4.1.3 requires, while the same bytes in one space are read.
	#[test]
	fn handshake_message_split_across_spaces_is_refused() {
		let identity = identity();
		let cert = identity.cert.der().clone();
		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert.clone()).unwrap();
		let client = rustls::ClientConfig::builder_with_provider(moq_crypto::provider::provider())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		let client = Arc::new(QuicClientConfig::new(Arc::new(client)));
		let server = QuicServerConfig::inner(
			vec![cert],
			PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into()),
		)
		.unwrap();
		let server = Arc::new(QuicServerConfig::new(Arc::new(server)));
		let params = TransportParameters::default();

		let mut session =
			crypto::ClientConfig::start_session(client, crate::Version::V1, "localhost", &params).unwrap();
		let mut hello = Vec::new();
		assert!(session.write_handshake(&mut hello).is_none());
		let (first, rest) = hello.split_at(hello.len() / 2);

		let start = || crypto::ServerConfig::start_session(server.clone(), crate::Version::V1, &params).unwrap();
		let mut whole = start();
		assert!(!whole.read_handshake(SpaceId::Initial, first).unwrap());
		assert!(whole.read_handshake(SpaceId::Initial, rest).unwrap());

		for space in [SpaceId::Handshake, SpaceId::Data] {
			let mut split = start();
			assert!(!split.read_handshake(SpaceId::Initial, first).unwrap());
			let err = split.read_handshake(space, rest).unwrap_err();
			assert_eq!(
				err.code,
				TransportErrorCode::crypto(rustls::AlertDescription::UnexpectedMessage.into()),
				"{space:?}"
			);
		}
	}

	/// A provider without the Initial suite fails each connection instead of borrowing
	/// another provider's suite.
	#[test]
	fn provider_without_initial_suite_fails_connections() {
		let mut provider = (*moq_crypto::provider::provider()).clone();
		provider
			.cipher_suites
			.retain(|suite| suite.suite() != rustls::CipherSuite::TLS13_AES_128_GCM_SHA256);
		let provider = Arc::new(provider);
		let identity = identity();

		let client = rustls::ClientConfig::builder_with_provider(provider.clone())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_root_certificates(rustls::RootCertStore::empty())
			.with_no_client_auth();
		let client = Arc::new(QuicClientConfig::new(Arc::new(client)));
		let params = TransportParameters::default();
		let err = crypto::ClientConfig::start_session(client, crate::Version::V1, "localhost", &params).err();
		assert!(matches!(err, Some(ConnectError::Tls(_))));

		let server = rustls::ServerConfig::builder_with_provider(provider)
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(
				vec![identity.cert.der().clone()],
				PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into()),
			)
			.unwrap();
		let server = QuicServerConfig::new(Arc::new(server));
		let dcid = ConnectionId::new(&[1; 8]);
		assert!(crypto::ServerConfig::initial_keys(&server, crate::Version::V1, dcid).is_none());
	}

	/// How a test key answers rustls's per-path methods, as a provider may
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Paths {
		/// Keeps rustls's default, refusing to seal or open per path
		Default,
		/// Seals and opens on every path with RFC 10069's nonce
		All,
		/// Seals on every path, but keeps rustls's default refusal to open
		SealOnly,
		/// Seals and opens every path with path 0's nonce, reusing each nonce on every path
		Ignored,
		/// Seals on every path, but opens per path by stripping the tag without checking it
		Unverified,
		/// Seals on every path, and opens per path after checking the tag, but keeps the tag in
		/// what it returns
		Unstripped,
	}

	/// A packet key on rind's AEAD, with rustls's nonces: on path 0 they are RFC 9001's, so it
	/// seals what rind-rustls's own key does.
	struct TestKey {
		key: rind::aead::Key,
		iv: Iv,
		paths: Paths,
	}

	impl TestKey {
		fn seal(&self, nonce: Nonce, header: &[u8], payload: &mut [u8]) -> Result<Tag, rustls::Error> {
			let nonce = rind::aead::Nonce::assume_unique_for_key(nonce.0);
			let tag = self
				.key
				.seal_in_place_separate_tag(nonce, header, payload)
				.map_err(|_| rustls::Error::EncryptError)?;
			Ok(Tag::from(tag.as_ref()))
		}

		fn open<'a>(&self, nonce: Nonce, header: &[u8], payload: &'a mut [u8]) -> Result<&'a [u8], rustls::Error> {
			let nonce = rind::aead::Nonce::assume_unique_for_key(nonce.0);
			match self.key.open_in_place(nonce, header, payload) {
				Ok(plain) => Ok(plain),
				Err(_) => Err(rustls::Error::DecryptError),
			}
		}
	}

	impl PacketKey for TestKey {
		fn encrypt_in_place(&self, packet: u64, header: &[u8], payload: &mut [u8]) -> Result<Tag, rustls::Error> {
			self.seal(Nonce::new(&self.iv, packet), header, payload)
		}

		fn encrypt_in_place_for_path(
			&self,
			path: u32,
			packet: u64,
			header: &[u8],
			payload: &mut [u8],
		) -> Result<Tag, rustls::Error> {
			match self.paths {
				Paths::All | Paths::SealOnly | Paths::Unverified | Paths::Unstripped => {
					self.seal(Nonce::for_path(path, &self.iv, packet), header, payload)
				}
				Paths::Ignored => self.encrypt_in_place(packet, header, payload),
				Paths::Default => unreachable!("a Default key is a Single, which keeps rustls's refusal"),
			}
		}

		fn decrypt_in_place<'a>(
			&self,
			packet: u64,
			header: &[u8],
			payload: &'a mut [u8],
		) -> Result<&'a [u8], rustls::Error> {
			self.open(Nonce::new(&self.iv, packet), header, payload)
		}

		fn decrypt_in_place_for_path<'a>(
			&self,
			path: u32,
			packet: u64,
			header: &[u8],
			payload: &'a mut [u8],
		) -> Result<&'a [u8], rustls::Error> {
			match self.paths {
				Paths::All => self.open(Nonce::for_path(path, &self.iv, packet), header, payload),
				Paths::Ignored => self.decrypt_in_place(packet, header, payload),
				Paths::Unverified => {
					let plain = payload.len().checked_sub(16).ok_or(rustls::Error::DecryptError)?;
					Ok(&payload[..plain])
				}
				Paths::Unstripped => {
					let plain = self
						.open(Nonce::for_path(path, &self.iv, packet), header, payload)?
						.len();
					Ok(&payload[..plain + 16])
				}
				Paths::SealOnly => Err(rustls::Error::DecryptError),
				Paths::Default => unreachable!("a Default key is a Single, which keeps rustls's refusal"),
			}
		}

		fn tag_len(&self) -> usize {
			16
		}

		fn confidentiality_limit(&self) -> u64 {
			u64::MAX
		}

		fn integrity_limit(&self) -> u64 {
			u64::MAX
		}
	}

	/// A [`TestKey`] that leaves rustls's default per-path methods in place
	struct Single(TestKey);

	impl PacketKey for Single {
		fn encrypt_in_place(&self, packet: u64, header: &[u8], payload: &mut [u8]) -> Result<Tag, rustls::Error> {
			self.0.encrypt_in_place(packet, header, payload)
		}

		fn decrypt_in_place<'a>(
			&self,
			packet: u64,
			header: &[u8],
			payload: &'a mut [u8],
		) -> Result<&'a [u8], rustls::Error> {
			self.0.decrypt_in_place(packet, header, payload)
		}

		fn tag_len(&self) -> usize {
			self.0.tag_len()
		}

		fn confidentiality_limit(&self) -> u64 {
			self.0.confidentiality_limit()
		}

		fn integrity_limit(&self) -> u64 {
			self.0.integrity_limit()
		}
	}

	/// A suite's QUIC keys: rind-rustls's header protection, and [`TestKey`]s
	struct TestAlgorithm {
		inner: &'static dyn rustls::quic::Algorithm,
		aead: &'static rind::aead::Algorithm,
		paths: Paths,
		/// Packet keys built, shared by the provider's suites
		built: &'static AtomicUsize,
	}

	impl rustls::quic::Algorithm for TestAlgorithm {
		fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn PacketKey> {
			self.built.fetch_add(1, Ordering::Relaxed);
			let key = TestKey {
				key: rind::aead::Key::new(self.aead, key.as_ref()).unwrap(),
				iv,
				paths: self.paths,
			};
			match self.paths {
				Paths::Default => Box::new(Single(key)),
				_ => Box::new(key),
			}
		}

		fn header_protection_key(&self, key: AeadKey) -> Box<dyn HeaderProtectionKey> {
			self.inner.header_protection_key(key)
		}

		fn aead_key_len(&self) -> usize {
			self.inner.aead_key_len()
		}
	}

	/// rind's AEAD for one of rind-rustls's TLS 1.3 suites
	fn aead(suite: CipherSuite) -> &'static rind::aead::Algorithm {
		match suite {
			CipherSuite::TLS13_AES_128_GCM_SHA256 => &rind::aead::AES_128_GCM,
			CipherSuite::TLS13_AES_256_GCM_SHA384 => &rind::aead::AES_256_GCM,
			CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => &rind::aead::CHACHA20_POLY1305,
			suite => panic!("rind-rustls offers no {suite:?}"),
		}
	}

	/// rind-rustls's provider with [`TestKey`]s on each TLS 1.3 suite, answering as `paths` says
	/// for that suite, and the count of packet keys its suites have built
	fn provider(paths: impl Fn(CipherSuite) -> Paths) -> (Arc<CryptoProvider>, &'static AtomicUsize) {
		let built: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
		let mut provider = rind_rustls::default_provider();
		for suite in &mut provider.cipher_suites {
			let SupportedCipherSuite::Tls13(inner) = *suite else {
				continue;
			};
			let quic = TestAlgorithm {
				inner: inner.quic.expect("rind-rustls's TLS 1.3 suites run QUIC"),
				aead: aead(inner.common.suite),
				paths: paths(inner.common.suite),
				built,
			};
			*suite = with_quic(inner, Some(Box::leak(Box::new(quic))));
		}
		(Arc::new(provider), built)
	}

	/// `inner` with `quic` as its QUIC keys, or none
	fn with_quic(inner: &Tls13CipherSuite, quic: Option<&'static dyn rustls::quic::Algorithm>) -> SupportedCipherSuite {
		SupportedCipherSuite::Tls13(Box::leak(Box::new(Tls13CipherSuite {
			common: CipherSuiteCommon {
				suite: inner.common.suite,
				hash_provider: inner.common.hash_provider,
				confidentiality_limit: inner.common.confidentiality_limit,
			},
			hkdf_provider: inner.hkdf_provider,
			aead_alg: inner.aead_alg,
			quic,
		})))
	}

	/// The QUIC suites `provider` offers, each with keys whose sending side is the client
	fn suites(provider: &CryptoProvider) -> Vec<(CipherSuite, Suite)> {
		let suites: Vec<_> = provider
			.cipher_suites
			.iter()
			.filter_map(|suite| Some((suite.suite(), suite.tls13()?.quic_suite()?)))
			.collect();
		assert_eq!(suites.len(), 3, "rind-rustls offers three TLS 1.3 suites");
		suites
	}

	/// The client's packet key and the server's key that opens it, on `suite`'s Initial keys
	fn key_pair(suite: &Suite) -> (Box<dyn PacketKey>, Box<dyn PacketKey>) {
		const DCID: [u8; 8] = [0x83, 0x94, 0xc8, 0xf0, 0x3e, 0x51, 0x57, 0x08];
		let client = suite.keys(&DCID, rustls::Side::Client, Version::V1);
		let server = suite.keys(&DCID, rustls::Side::Server, Version::V1);
		(client.local.packet, server.remote.packet)
	}

	const HEADER: &[u8] = b"a short header";
	const PAYLOAD: &[u8] = b"a payload of frames";

	/// `PAYLOAD` sealed by kuic on `path`, header first and tag last
	fn seal(key: &dyn crypto::PacketKey, path: path::Id, packet: u64) -> Vec<u8> {
		let mut buf = [HEADER, PAYLOAD, &[0; 16]].concat();
		key.encrypt(path, packet, &mut buf, HEADER.len());
		buf
	}

	/// What kuic opens of `sealed` on `path`
	fn open(key: &dyn crypto::PacketKey, path: path::Id, packet: u64, sealed: &[u8]) -> Result<BytesMut, CryptoError> {
		let mut payload = BytesMut::from(&sealed[HEADER.len()..]);
		key.decrypt(path, packet, HEADER, &mut payload)?;
		Ok(payload)
	}

	/// `PAYLOAD` sealed by rustls's single-path method, as kuic sealed every packet before paths
	fn sealed_single_path(key: &dyn PacketKey, packet: u64) -> Vec<u8> {
		let mut payload = PAYLOAD.to_vec();
		let tag = key.encrypt_in_place(packet, HEADER, &mut payload).unwrap();
		[HEADER, &payload, tag.as_ref()].concat()
	}

	/// Only a provider whose every QUIC suite seals and opens per path, with a nonce of the path's
	/// own, supports multipath: a provider may refuse both, seal without opening, ignore the path,
	/// open without checking the tag, or open but return the tag with the payload. A TLS 1.3 suite
	/// without QUIC keys never runs on QUIC, so the probe skips it.
	#[test]
	fn multipath_needs_every_suite_per_path() {
		assert!(multipath(&provider(|_| Paths::All).0));
		for paths in [
			Paths::Default,
			Paths::SealOnly,
			Paths::Ignored,
			Paths::Unverified,
			Paths::Unstripped,
		] {
			assert!(!multipath(&provider(|_| paths).0), "{paths:?}");
			let one = |suite| match suite {
				CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => paths,
				_ => Paths::All,
			};
			assert!(!multipath(&provider(one).0), "{paths:?} on one suite");
		}

		let mut tls12 = (*provider(|_| Paths::All).0).clone();
		tls12.cipher_suites.retain(|suite| suite.tls13().is_none());
		assert!(!multipath(&tls12), "a provider without QUIC suites");

		let without_quic = |suite: &mut SupportedCipherSuite| {
			if let SupportedCipherSuite::Tls13(inner) = *suite {
				*suite = with_quic(inner, None);
			}
		};
		let mut partly = (*provider(|_| Paths::All).0).clone();
		without_quic(
			partly
				.cipher_suites
				.iter_mut()
				.find(|suite| suite.tls13().is_some())
				.unwrap(),
		);
		assert!(multipath(&partly), "one TLS 1.3 suite without QUIC keys");
		partly.cipher_suites.iter_mut().for_each(without_quic);
		assert!(!multipath(&partly), "TLS 1.3 suites, none with QUIC keys");
	}

	/// rind-rustls's provider, which `moq_crypto` installs as the process default, seals and opens
	/// per path on every suite, as both configs report.
	#[test]
	fn rind_rustls_supports_multipath() {
		assert!(multipath(&moq_crypto::provider::rind()));

		let identity = identity();
		let server = QuicServerConfig::inner(
			vec![identity.cert.der().clone()],
			PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into()),
		)
		.unwrap();
		assert!(crypto::ServerConfig::multipath(&QuicServerConfig::new(Arc::new(
			server
		))));
		let client = rustls::ClientConfig::builder_with_provider(moq_crypto::provider::provider())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_root_certificates(rustls::RootCertStore::empty())
			.with_no_client_auth();
		assert!(crypto::ClientConfig::multipath(&QuicClientConfig::new(Arc::new(
			client
		))));
	}

	/// The configs ask the provider once between them, when first asked: building them and
	/// starting sessions on them derive no keys, so a handshake never pays for the probe, and a
	/// server config on the client's provider reuses the client's.
	#[test]
	fn configs_probe_once_off_the_handshake() {
		let identity = identity();
		let params = TransportParameters::default();
		let mut probed = Vec::new();
		for paths in [Paths::All, Paths::Default] {
			let (provider, built) = provider(|_| paths);
			let client = rustls::ClientConfig::builder_with_provider(provider.clone())
				.with_protocol_versions(&[&rustls::version::TLS13])
				.unwrap()
				.with_root_certificates(rustls::RootCertStore::empty())
				.with_no_client_auth();
			let client = Arc::new(QuicClientConfig::new(Arc::new(client)));
			let server = rustls::ServerConfig::builder_with_provider(provider)
				.with_protocol_versions(&[&rustls::version::TLS13])
				.unwrap()
				.with_no_client_auth()
				.with_single_cert(
					vec![identity.cert.der().clone()],
					PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into()),
				)
				.unwrap();
			let server = Arc::new(QuicServerConfig::new(Arc::new(server)));
			crypto::ClientConfig::start_session(client.clone(), crate::Version::V1, "localhost", &params).unwrap();
			crypto::ServerConfig::start_session(server.clone(), crate::Version::V1, &params).unwrap();
			assert_eq!(built.load(Ordering::Relaxed), 0, "{paths:?}");

			let expected = paths == Paths::All;
			assert_eq!(crypto::ClientConfig::multipath(&*client), expected);
			let once = built.load(Ordering::Relaxed);
			assert!(once > 0);
			assert_eq!(crypto::ClientConfig::multipath(&*client), expected);
			assert_eq!(crypto::ServerConfig::multipath(&*server), expected);
			assert_eq!(crypto::ServerConfig::multipath(&*server), expected);
			assert_eq!(built.load(Ordering::Relaxed), once, "{paths:?}");
			probed.push(once);
		}
		// Passing probes every suite; the first refusal ends it after one.
		let (provider, _) = provider(|_| Paths::All);
		assert_eq!(probed[0], suites(&provider).len() * probed[1]);
	}

	/// A provider cloned from another offers the same suites, which its configs answer from the
	/// first's probe, while a provider with suites of its own probes them
	#[test]
	fn providers_sharing_suites_probe_once() {
		let config = |provider: Arc<CryptoProvider>| {
			let client = rustls::ClientConfig::builder_with_provider(provider)
				.with_protocol_versions(&[&rustls::version::TLS13])
				.unwrap()
				.with_root_certificates(rustls::RootCertStore::empty())
				.with_no_client_auth();
			QuicClientConfig::new(Arc::new(client))
		};
		let (first, built) = provider(|_| Paths::All);
		assert!(crypto::ClientConfig::multipath(&config(first.clone())));
		let once = built.load(Ordering::Relaxed);
		assert!(once > 0);
		let cloned = Arc::new(CryptoProvider::clone(&first));
		assert!(crypto::ClientConfig::multipath(&config(cloned)));
		assert_eq!(built.load(Ordering::Relaxed), once, "the clone probed its suites again");
		let (other, other_built) = provider(|_| Paths::All);
		assert!(crypto::ClientConfig::multipath(&config(other)));
		assert_eq!(other_built.load(Ordering::Relaxed), once, "new suites went unprobed");
	}

	/// Path 0 seals the bytes kuic sealed before paths on every suite of rind-rustls's provider,
	/// and on keys that refuse per-path calls, so it never asks for the per-path methods. The test
	/// keys seal what rind-rustls's own keys do.
	#[test]
	fn path_zero_seals_as_before() {
		let rind: Vec<_> = suites(&moq_crypto::provider::rind())
			.into_iter()
			.map(|(name, suite)| {
				let (send, recv) = key_pair(&suite);
				let sealed = seal(&send, path::Id::ZERO, 7);
				assert_eq!(sealed, sealed_single_path(&*send, 7), "{name:?}");
				assert_eq!(open(&recv, path::Id::ZERO, 7, &sealed).unwrap(), PAYLOAD, "{name:?}");
				(name, sealed)
			})
			.collect();

		for paths in [Paths::Default, Paths::SealOnly, Paths::All] {
			for ((name, suite), (_, expected)) in suites(&provider(|_| paths).0).into_iter().zip(&rind) {
				let (send, recv) = key_pair(&suite);
				let sealed = seal(&send, path::Id::ZERO, 7);
				assert_eq!(&sealed, expected, "{name:?} on {paths:?}");
				assert_eq!(open(&recv, path::Id::ZERO, 7, &sealed).unwrap(), PAYLOAD, "{name:?}");
			}
		}
	}

	/// A key seals on path 3 as its own per-path method does, which differs from path 0, and
	/// opens it on path 3 only, on rind-rustls's provider and the test key alike. Keys that cannot
	/// open per path refuse it instead of panicking.
	#[test]
	fn seals_and_opens_on_path_3() {
		let path = path::Id(3);
		let providers = [moq_crypto::provider::rind(), provider(|_| Paths::All).0];
		for (name, suite) in providers.iter().flat_map(|provider| suites(provider)) {
			let (send, recv) = key_pair(&suite);
			let sealed = seal(&send, path, 9);
			let mut payload = PAYLOAD.to_vec();
			let tag = send.encrypt_in_place_for_path(3, 9, HEADER, &mut payload).unwrap();
			assert_eq!(sealed, [HEADER, &payload, tag.as_ref()].concat(), "{name:?}");
			assert_ne!(sealed, sealed_single_path(&*send, 9), "{name:?}");

			assert_eq!(open(&recv, path, 9, &sealed).unwrap(), PAYLOAD, "{name:?}");
			for other in [path::Id::ZERO, path::Id(2), path::Id(4), path::Id(3 << 16)] {
				assert!(open(&recv, other, 9, &sealed).is_err(), "{name:?} on {other:?}");
			}
			assert!(open(&recv, path, 10, &sealed).is_err(), "{name:?} as another packet");

			let receiver = |paths| {
				let (provider, _) = provider(|_| paths);
				key_pair(&suites(&provider).into_iter().find(|(s, _)| *s == name).unwrap().1).1
			};
			for paths in [Paths::Default, Paths::SealOnly] {
				assert!(
					open(&receiver(paths), path, 9, &sealed).is_err(),
					"{name:?} on {paths:?}"
				);
			}
		}
	}

	/// A key that refuses to seal on another path panics rather than leave the packet unsealed. Only
	/// a provider whose probe passed is asked to, so this is a provider breaking its own answer.
	#[test]
	#[should_panic(expected = "the provider sealed the packet")]
	fn refused_seal_panics() {
		let (provider, _) = provider(|_| Paths::Default);
		let (send, _) = key_pair(&suites(&provider).remove(0).1);
		seal(&send, path::Id(3), 9);
	}

	/// A path ID, drawing 0, 1, and the largest as often as any other
	fn path_id() -> impl Strategy<Value = u32> {
		prop_oneof![Just(0), Just(1), Just(u32::MAX), any::<u32>()]
	}

	proptest! {
		/// kuic seals on any path exactly as the key's method for it does: path 0 as the
		/// single-path method, any other path as the per-path method, and opens only on that path.
		/// rind-rustls's keys, which rind-rustls checks against picoquic's vector, and the test key
		/// seal the same bytes and open each other's.
		#[test]
		fn dispatches_by_path(
			path in path_id(),
			other in path_id(),
			packet in prop_oneof![Just(0), Just((1u64 << 62) - 1), 0..1u64 << 62],
			payload in proptest::collection::vec(any::<u8>(), 0..64),
		) {
			prop_assume!(path != other);
			static ALL: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| provider(|_| Paths::All).0);
			let rind = moq_crypto::provider::rind();
			for ((name, real), (_, test)) in suites(&rind).into_iter().zip(suites(&ALL)) {
				let real = key_pair(&real);
				let test = key_pair(&test);
				let mut sealed = Vec::new();
				for (send, recv) in [(&real.0, &test.1), (&test.0, &real.1)] {
					let mut buf = [HEADER, &payload, &[0; 16]].concat();
					crypto::PacketKey::encrypt(send, path::Id(path), packet, &mut buf, HEADER.len());

					let mut expected = payload.clone();
					let tag = match path {
						0 => send.encrypt_in_place(packet, HEADER, &mut expected),
						path => send.encrypt_in_place_for_path(path, packet, HEADER, &mut expected),
					}
					.unwrap();
					prop_assert_eq!(&buf[HEADER.len()..], &[&expected[..], tag.as_ref()].concat()[..], "{:?}", name);

					let mut opened = BytesMut::from(&buf[HEADER.len()..]);
					prop_assert!(crypto::PacketKey::decrypt(recv, path::Id(other), packet, HEADER, &mut opened.clone()).is_err());
					crypto::PacketKey::decrypt(recv, path::Id(path), packet, HEADER, &mut opened).unwrap();
					prop_assert_eq!(&opened[..], &payload[..]);
					sealed.push(buf);
				}
				prop_assert_eq!(&sealed[0], &sealed[1], "{:?}: rind-rustls against the test key", name);
			}
		}
	}
}
