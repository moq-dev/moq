//! The rustls-backed kuic stack on the worker's UDP path.
//!
//! TLS goes through rustls, which is what the rest of this workspace speaks,
//! so a build selecting this backend links one TLS stack instead of two.
//!
//! [`kuic::endpoint::Endpoint`] holds the connection-id routing table, mints and
//! retires ids, answers unsupported versions, and buffers half-open
//! handshakes. So [`Endpoint`] here is mostly the socket plumbing around it,
//! plus the parts that are ours: the accept backlog, shard steering, and the
//! driver task per connection.

mod connection;
mod endpoint;
pub mod recv;
pub mod send;

pub use connection::Connection;
pub use endpoint::Endpoint;

pub(crate) use connection::Shared;

use std::{num::NonZeroU64, sync::Arc};

use super::qlog;
use super::{Error, client, server, transport};
use crate::udp;

/// Streams of each kind a peer may have open at once.
const MAX_STREAMS: u64 = 1024;
/// Per-stream flow control credit, which returns as bytes are read, so it only paces a stream.
/// The same default as moq-tokio's `[quic] stream_receive_window`.
const STREAM_WINDOW: u32 = 4 * 1024 * 1024;
/// Per-connection flow control credit, which also bounds incomplete messages, so it has to fit
/// the largest unit, `MIN_RECEIVE_WINDOW`: one 1 MiB segment. The same default as moq-tokio's
/// `[quic] receive_window`.
const CONNECTION_WINDOW: u32 = 4 * 1024 * 1024;
const _: () = assert!(CONNECTION_WINDOW as u64 >= moq_net::transport::MIN_RECEIVE_WINDOW);
/// Unacknowledged outgoing data to buffer, whatever the peer allows.
const SEND_WINDOW: u32 = 4 * 1024 * 1024;
/// Datagram bytes to buffer in each direction, about 64 full-size datagrams.
const DATAGRAM_WINDOW: usize = 96 * 1024;

fn ecn_to_quic(ecn: udp::Ecn) -> kuic::EcnCodepoint {
	match ecn {
		udp::Ecn::Ect0 => kuic::EcnCodepoint::Ect0,
		udp::Ecn::Ect1 => kuic::EcnCodepoint::Ect1,
		udp::Ecn::Ce => kuic::EcnCodepoint::Ce,
	}
}

fn ecn_from_quic(ecn: kuic::EcnCodepoint) -> udp::Ecn {
	match ecn {
		kuic::EcnCodepoint::Ect0 => udp::Ecn::Ect0,
		kuic::EcnCodepoint::Ect1 => udp::Ecn::Ect1,
		kuic::EcnCodepoint::Ce => udp::Ecn::Ce,
	}
}

impl From<kuic::connection::Error> for Error {
	fn from(err: kuic::connection::Error) -> Self {
		use kuic::connection::Error as ConnectionError;
		match err {
			ConnectionError::ApplicationClosed(close) => Self::App {
				code: close.error_code.into_inner(),
				reason: close.reason,
			},
			// A local close reports the code it sent, as the peer sees it.
			ConnectionError::LocallyClosed { code, reason } => Self::App {
				code: code.into_inner(),
				reason,
			},
			ConnectionError::ConnectionClosed(close) => Self::Transport {
				code: close.error_code.into(),
				reason: close.reason,
			},
			ConnectionError::TransportError(err) => Self::Transport {
				code: err.code.into(),
				reason: err.reason,
			},
			ConnectionError::TimedOut | ConnectionError::HandshakeTimeout => Self::TimedOut,
			// The rest (a stateless reset, an unsupported version, exhausted
			// ids) have no code to report.
			err => Self::Quic(err.to_string()),
		}
	}
}

/// The endpoint-wide configuration: how connection ids are minted, the reset key, and what to
/// serve.
pub(crate) fn endpoint_config(
	shard: Option<kuic_sock::shard::Shard>,
	config: &super::endpoint::Config,
	server: Option<kuic::server::Config>,
) -> kuic::endpoint::Config {
	let mut endpoint = kuic::endpoint::Config::default();
	endpoint.server = server;
	endpoint.provider = config.provider.clone();
	// The random ids below validate a predecessor's too, so the reset reaches them.
	endpoint.reset_secret = config.reset_secret;
	// The steering filter recognizes short headers by their fixed bit, and so does whatever
	// steers for a caller's generator.
	endpoint.grease_quic_bit = shard.is_none() && config.cid_generator.is_none();
	// kuic asks its generator for every id it issues, dials and rotations
	// alike, so naming the shard here steers all of them. Random rather than
	// hashed ids, so neither path gives up nonce bytes to a signature.
	endpoint.cid_generator = Some(match &config.cid_generator {
		Some(generator) => generator.clone(),
		None => {
			let mut cids = kuic::RandomConnectionIdGenerator::default();
			if let Some(shard) = shard {
				cids.set_shard(shard.index(), shard.count())
					.set_generations(shard.generations());
			}
			Arc::new(cids)
		}
	});
	endpoint
}

/// Dial as `config` says.
pub(crate) fn client_config(config: &client::Config) -> Result<kuic::client::Config, Error> {
	let mut client = kuic::client::Config::new(config.tls.clone());
	client.transport = transport_config(&config.transport)?;
	with_qlog(&mut client.transport, &config.transport, qlog::Side::Client);
	Ok(client)
}

/// Serve as `config` says.
pub(crate) fn server_config(config: &server::Config) -> Result<kuic::server::Config, Error> {
	let mut server = kuic::server::Config::new(config.tls.clone());
	server.transport = transport_config(&config.transport)?;
	with_qlog(&mut server.transport, &config.transport, qlog::Side::Server);
	Ok(server)
}

/// Attach the configured qlog sink, if any.
///
/// kuic holds one sink per transport config, which is per endpoint on the
/// accept side and per dial on the connect side; its events carry the
/// connection's qlog `group_id` either way.
fn with_qlog(transport: &mut kuic::transport::Config, config: &transport::Config, side: qlog::Side) {
	let Some(sink) = config.qlog.clone() else {
		return;
	};

	let mut qlog = kuic::transport::qlog::Config::default();
	qlog.writer = Some(sink.trace(side));
	transport.qlog = qlog.into_stream();
}

/// The per-connection knobs both roles share.
fn transport_config(config: &transport::Config) -> Result<kuic::transport::Config, Error> {
	let mut transport = kuic::transport::Config::default();
	transport.idle_timeout = config.idle_timeout;
	transport.handshake_timeout = config.handshake_timeout;
	transport.ping_interval = config.ping_interval;
	// Our defaults where the caller set none, rather than kuic's; the rate caps pass through.
	transport.limits = config.limits;
	let limits = &mut transport.limits;
	limits.max_streams = limits.max_streams.or(NonZeroU64::new(MAX_STREAMS));
	limits.receive_window = limits.receive_window.or(NonZeroU64::new(CONNECTION_WINDOW.into()));
	limits.stream_receive_window = limits.stream_receive_window.or(NonZeroU64::new(STREAM_WINDOW.into()));
	limits.send_window = limits.send_window.or(NonZeroU64::new(SEND_WINDOW.into()));
	transport.datagram.receive_buffer = Some(DATAGRAM_WINDOW);
	transport.datagram.send_buffer = DATAGRAM_WINDOW;
	// kuic probes by default; the 1200-byte floor reaches every path.
	if !config.mtu_discovery {
		transport.mtu = None;
	}
	transport.congestion = config.congestion.clone();
	// A value that cannot go on the wire is an error: clamping it would ignore what was set.
	transport.validate()?;
	Ok(transport)
}

#[cfg(test)]
mod tests {
	use std::num::NonZeroU64;

	use super::{CONNECTION_WINDOW, MAX_STREAMS, SEND_WINDOW, STREAM_WINDOW, transport, transport_config};
	use crate::quic::Rate;

	/// `None` turns the idle timeout off; it used to be spelled as a zero, which
	/// kuic refuses.
	#[test]
	fn no_idle_timeout_validates() {
		let config = transport::Config {
			idle_timeout: None,
			..Default::default()
		};
		assert_eq!(transport_config(&config).expect("valid").idle_timeout, None);
	}

	#[test]
	fn limits_default_to_the_fixed_credits() {
		let limits = transport_config(&transport::Config::default())
			.expect("defaults")
			.limits;
		assert_eq!(limits.max_streams, NonZeroU64::new(MAX_STREAMS));
		assert_eq!(limits.stream_receive_window, NonZeroU64::new(STREAM_WINDOW.into()));
		assert_eq!(limits.receive_window, NonZeroU64::new(CONNECTION_WINDOW.into()));
		assert_eq!(limits.send_window, NonZeroU64::new(SEND_WINDOW.into()));
	}

	#[test]
	fn configured_limits_replace_the_defaults() {
		let mut config = transport::Config::default();
		config.limits.receive_window = NonZeroU64::new(256 << 20);
		config.limits.stream_receive_window = NonZeroU64::new(8 << 20);
		config.limits.send_window = NonZeroU64::new(32 << 20);
		config.limits.receive_rate = Some(Rate::BytesPerSecond(NonZeroU64::new(125_000).unwrap()));
		config.limits.send_rate = Some(Rate::Unlimited);

		let limits = transport_config(&config).expect("windows").limits;
		assert_eq!(limits.receive_window, NonZeroU64::new(256 << 20));
		assert_eq!(limits.stream_receive_window, NonZeroU64::new(8 << 20));
		assert_eq!(limits.send_window, NonZeroU64::new(32 << 20));
		assert_eq!(limits.receive_rate, config.limits.receive_rate);
		assert_eq!(limits.send_rate, config.limits.send_rate);
	}

	#[test]
	fn a_receive_window_past_a_varint_is_an_error() {
		let mut over = transport::Config::default();
		over.limits.receive_window = NonZeroU64::new(1 << 62);
		let err = transport_config(&over).expect_err("past a varint");
		assert!(err.to_string().contains("receive_window"), "{err}");

		let mut over = transport::Config::default();
		over.limits.stream_receive_window = NonZeroU64::new(u64::MAX);
		let err = transport_config(&over).expect_err("past a varint");
		assert!(err.to_string().contains("stream_receive_window"), "{err}");
	}

	/// A caller's generator issues every id, and the fixed bit stays ungreased for whatever
	/// steers by it, with or without a shard; only an unsteered default endpoint greases.
	#[test]
	fn a_custom_generator_keeps_the_fixed_bit() {
		use std::sync::Arc;

		let generator: Arc<dyn kuic::CidGenerator> = Arc::new(kuic::RandomConnectionIdGenerator::new(12));
		let config = crate::quic::endpoint::Config {
			cid_generator: Some(generator.clone()),
			..Default::default()
		};
		let endpoint = super::endpoint_config(None, &config, None);
		assert!(!endpoint.grease_quic_bit);
		assert!(Arc::ptr_eq(endpoint.cid_generator.as_ref().unwrap(), &generator));

		let default = super::endpoint_config(None, &crate::quic::endpoint::Config::default(), None);
		assert!(default.grease_quic_bit);
	}
}
