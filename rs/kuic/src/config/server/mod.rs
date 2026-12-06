//! Accepting incoming connections

use std::{
	fmt,
	net::{SocketAddrV4, SocketAddrV6},
	sync::Arc,
};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::crypto::rustls::QuicServerConfig;
use crate::{
	Duration,
	crypto::{self, HandshakeTokenKey},
	transport,
};

pub(crate) mod validation_token;

/// Parameters governing incoming connections
///
/// Default values should be suitable for most internet applications.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// Transport configuration to use for incoming connections
	pub transport: transport::Config,

	/// TLS configuration used for incoming connections
	pub(crate) crypto: Arc<dyn crypto::ServerConfig>,

	/// Configuration for sending and handling validation tokens
	pub(crate) validation_token: validation_token::Config,

	/// Duration after a retry token was issued for which it's considered valid, 15 seconds by
	/// default
	pub(crate) retry_token_lifetime: Duration,

	/// Whether to allow clients to migrate to new addresses
	///
	/// Improves behavior for clients that move between different internet connections or suffer NAT
	/// rebinding. Enabled by default.
	pub migration: bool,

	/// The preferred IPv4 address that will be communicated to clients during handshaking
	///
	/// If the client is able to reach this address, it will switch to it.
	pub preferred_address_v4: Option<SocketAddrV4>,

	/// The preferred IPv6 address that will be communicated to clients during handshaking
	///
	/// If the client is able to reach this address, it will switch to it.
	pub preferred_address_v6: Option<SocketAddrV6>,

	/// Maximum number of incoming connection attempts to hold before they become active
	///
	/// An attempt counts toward this limit from the time its initial packet is received until it is
	/// either registered as an active connection or otherwise disposed of. While this limit is
	/// reached, new incoming connection attempts are not admitted. Larger values have greater
	/// worst-case memory consumption, but accommodate greater application latency in handling
	/// incoming connection attempts.
	///
	/// The default value is set to 65536. The bytes the attempts hold are bounded separately, so
	/// large datagrams cannot raise memory use past the shared budget however many attempts fit.
	pub max_incoming: usize,

	/// Maximum number of received bytes to buffer for each incoming connection attempt
	///
	/// This limit governs the first packet and those received after it, until the attempt is either
	/// registered as an active connection or otherwise disposed of. Each packet counts its length
	/// plus the fixed size of the record holding it, so a flood of tiny packets is bounded by the
	/// memory it takes. Packets received in excess of this limit are dropped, which may require
	/// handshake data to be retransmitted.
	///
	/// The default value is 10 MiB. Early-data packets are discarded.
	pub(crate) incoming_buffer_size: u64,

	/// Maximum number of received bytes to buffer collectively for all incoming connection attempts
	///
	/// This limit governs each attempt's first packet and those received after it, counted as for
	/// [`incoming_buffer_size`](Self::incoming_buffer_size), until the attempt is either
	/// registered as an active connection or otherwise disposed of. An Initial that would
	/// exceed it is dropped, as is any later packet, which may require handshake data to be
	/// retransmitted.
	///
	/// The default value is set to 100 MiB--a generous amount that still prevents memory
	/// exhaustion in most contexts.
	pub(crate) incoming_buffer_size_total: u64,

	/// Used to generate one-time AEAD keys to protect handshake tokens, or `None` when the provider
	/// lacks the suites they need, which refuses every connection
	pub(crate) token_key: Option<Arc<dyn HandshakeTokenKey>>,
}

impl Config {
	/// Run the handshake with `tls`, with the default settings and a random handshake token key
	///
	/// The config must enable TLS 1.3, or every incoming connection fails its handshake.
	/// Early data stays off: if `tls` accepts it, the connection uses a copy that does not.
	///
	/// Tokens are sealed on the config's own provider, which needs TLS13_AES_128_GCM_SHA256 and
	/// TLS13_AES_256_GCM_SHA384 with QUIC support: without them, every connection is refused.
	pub fn new(tls: Arc<rustls::ServerConfig>) -> Self {
		Self::from_crypto(Arc::new(QuicServerConfig::new(tls)))
	}

	/// Serve any crypto, such as the fuzz target's plaintext
	///
	/// Crypto without a rustls provider, such as the plaintext, seals its tokens on rind.
	pub(crate) fn from_crypto(crypto: Arc<dyn crypto::ServerConfig>) -> Self {
		let provider = crypto.provider().cloned().unwrap_or_else(moq_crypto::provider::rind);
		let mut master_key = [0u8; 64];
		crate::entropy::secret(&provider, &mut master_key);
		let token_key = crypto::provider::TokenKey::new(&provider, &master_key)
			.map(|key| Arc::new(key) as Arc<dyn HandshakeTokenKey>);

		Self {
			transport: transport::Config::default(),
			crypto,
			validation_token: validation_token::Config::default(),
			retry_token_lifetime: Duration::from_secs(15),
			migration: true,
			preferred_address_v4: None,
			preferred_address_v6: None,
			max_incoming: 1 << 16,
			incoming_buffer_size: 10 << 20,
			incoming_buffer_size_total: 100 << 20,
			token_key,
		}
	}

	/// Present `cert_chain`, signed for by `key`, with the default settings
	pub fn with_single_cert(
		cert_chain: Vec<CertificateDer<'static>>,
		key: PrivateKeyDer<'static>,
	) -> Result<Self, rustls::Error> {
		Ok(Self::new(Arc::new(QuicServerConfig::inner(cert_chain, key)?)))
	}
}

impl Config {
	pub(crate) fn has_preferred_address(&self) -> bool {
		self.preferred_address_v4.is_some() || self.preferred_address_v6.is_some()
	}
}

impl fmt::Debug for Config {
	fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt.debug_struct("Config")
			.field("transport", &self.transport)
			// crypto not debug
			// token not debug
			.field("retry_token_lifetime", &self.retry_token_lifetime)
			.field("validation_token", &self.validation_token)
			.field("migration", &self.migration)
			.field("preferred_address_v4", &self.preferred_address_v4)
			.field("preferred_address_v6", &self.preferred_address_v6)
			.field("max_incoming", &self.max_incoming)
			.field("incoming_buffer_size", &self.incoming_buffer_size)
			.field("incoming_buffer_size_total", &self.incoming_buffer_size_total)
			.finish_non_exhaustive()
	}
}
