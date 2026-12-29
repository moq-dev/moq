//! The multi-connection endpoint: one socket, many QUIC connections.
//!
//! An [`Endpoint`] owns a [`udp::Socket`](crate::udp::Socket) and routes
//! every received datagram to the connection its destination connection id
//! names: dials share the socket with accepted connections, which is what
//! lets one worker socket carry a relay's inbound sessions and its upstream
//! cluster dials at once. A single demux task receives; each connection keeps
//! a driver task of its own for timers and egress.
//!
//! The default connection ID generator issues 8 random bytes, fixed-length
//! because a short header does not encode the id's length. Custom generators
//! may choose another length and encoding. Ids
//! rotate as peers consume them (`NEW_CONNECTION_ID`), so a migrating client
//! stays routable; an Initial for an unsupported version gets a version
//! negotiation packet back.
//!
//! The socket is the endpoint's identity. Its worker is where the demux and
//! every connection driver run, whichever thread built the endpoint. A socket
//! adopted as a member of a steered `SO_REUSEPORT` group (one worker per core
//! on one port; see [`udp::Bound`](crate::udp::Bound)) brings its slot along,
//! and every ID from the default generator then names that shard
//! (`kuic::RandomConnectionIdGenerator::set_shard`), so the kernel keeps
//! delivering a connection's packets to the worker that owns it. A custom
//! generator on a steered socket must preserve that property. Dials
//! through the endpoint carry it too, which is what steers a cluster peer's
//! responses back to the dialing worker.
//!
//! With [`Config::demux`] the socket also carries WebRTC and SRT, which the endpoint hands to
//! their stacks; see [`demux`](super::demux).

use super::server;

pub use super::driver::Endpoint;

/// What an endpoint serves, beyond dialing.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// Tracks accepted connections from admission until transport closure.
	pub admission: kuic_sock::admission::Admission,
	/// Accept incoming connections with this configuration. Without it the
	/// endpoint only dials, and inbound handshakes are dropped.
	pub server: Option<server::Config>,

	/// How many incoming connections may await acceptance at once (default 1024).
	///
	/// This bounds both handshakes in flight and completed connections queued
	/// for [`Endpoint::accept`]. Handshakes from peers that have not proven
	/// their address are held to it apart from those that have, so spoofed
	/// addresses cannot crowd out real peers. Past the cap, an unproven peer is
	/// asked to prove its address with a QUIC Retry, and a proven peer's Initial
	/// is dropped. A real peer retransmits, and lands once the application
	/// drains the backlog or a handshake ends. Zero drops every Initial.
	pub backlog: usize,

	/// How incoming handshakes are bounded.
	pub handshake: super::handshake::Config,

	/// The random 32-byte secret the stateless reset key is derived from, or
	/// `None` for a random key per endpoint.
	///
	/// A restarted endpoint given the same secret resets its predecessor's
	/// connections instead of leaving peers to wait out their idle timeout. Live
	/// endpoints sharing it reset each other's, so only share it behind one
	/// address that routes by connection ID.
	pub reset_secret: Option<[u8; 32]>,

	/// The provider the endpoint's reset and connection ID keys run on, or `None` for the
	/// [`server`](Self::server) config's, else the process default, which rind becomes when
	/// none is installed.
	///
	/// Every dial's TLS config must be built on the same handle, so set it to the one a client-only
	/// endpoint's dials use.
	pub provider: Option<std::sync::Arc<rustls::crypto::CryptoProvider>>,

	/// Share the socket with WebRTC and SRT, or `None` to read every datagram as QUIC.
	///
	/// The [`Port`](super::demux::Port) must be made from the same socket, and serves one
	/// endpoint. The socket needs more than 32 send buffers of 64 KiB, which the default
	/// [`udp::Config`](crate::udp::Config) gives it, so that answers leave QUIC some. The endpoint
	/// then never greases the QUIC bit, which tells the protocols apart.
	pub demux: Option<super::demux::Port>,

	/// The generator for every connection ID the endpoint issues, in place of random ones naming
	/// the socket's shard, if any. A socket in a steered group still needs IDs naming its shard.
	pub cid_generator: Option<std::sync::Arc<dyn super::CidGenerator>>,
}

// By hand, so the reset secret never reaches a log.
impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Config")
			.field("admission", &self.admission)
			.field("server", &self.server)
			.field("backlog", &self.backlog)
			.field("handshake", &self.handshake)
			.field("reset_secret", &self.reset_secret.map(|_| "[redacted]"))
			.field("provider", &self.provider)
			.field("demux", &self.demux)
			.field("cid_generator", &self.cid_generator.is_some())
			.finish()
	}
}

impl Default for Config {
	fn default() -> Self {
		Self {
			server: None,
			admission: Default::default(),
			backlog: 1024,
			handshake: Default::default(),
			reset_secret: None,
			provider: None,
			demux: None,
			cid_generator: None,
		}
	}
}

impl Config {
	/// Accept incoming connections with `server`, on top of dialing.
	pub fn with_server(mut self, server: server::Config) -> Self {
		self.server = Some(server);
		self
	}
}
