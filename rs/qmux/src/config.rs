use std::time::Duration;

#[cfg(feature = "native")]
use kio::clock::Instant;
use kuic::{Limits, VarInt, connection::mux};

use crate::Version;

/// The default and minimum `max_record_size`: 16 KiB less a 2-byte Size field
const DEFAULT_MAX_RECORD_SIZE: u64 = 16382;

/// How the application-level protocol is determined for a session.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub enum Protocol {
	/// No application protocol.
	#[default]
	None,

	/// Advertise these protocols and negotiate one in-band, via the QMux
	/// `application_protocols` transport parameter (preference order).
	///
	/// For transports without ALPN (TCP, Unix sockets). Both peers must opt in:
	/// receiving the parameter while *not* in this mode is a protocol error, and so is
	/// agreeing on none ([`Error::TransportParameter`](crate::Error::TransportParameter)).
	/// The agreed protocol is resolved by the time
	/// [`Session::connect`](crate::Session::connect) / [`accept`](crate::Session::accept)
	/// returns.
	Negotiate(Vec<String>),

	/// Already negotiated out of band (TLS / WebSocket ALPN). Reported as-is;
	/// the `application_protocols` parameter is never sent, and receiving it is
	/// a protocol error.
	Negotiated(String),
}

/// Configuration for a QMux session.
///
/// Construct with [`Config::new`] and set the public fields you
/// need. The transport entry points take this same config.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
	/// Wire format version.
	pub version: Version,
	/// How the application protocol is determined. See [`Protocol`].
	pub protocol: Protocol,

	/// Flow-control windows and stream counts. Each `None` takes its default: 100 streams of
	/// each direction, a 1 MiB connection window, a 256 KiB stream window, and 8 MiB of
	/// outgoing data held until acknowledged. A rate cap is refused: use the session pacer instead.
	pub limits: Limits,

	/// Close the session after this long without hearing from the peer, or `None` to never time
	/// out. Zero is refused. On the record-framed drafts (QMux01+) the smaller of the two peers'
	/// values applies, floored at one second so a peer can't drive the probe rate. QMux00
	/// negotiates none: its WebSocket Ping uses this value as set, and other transports run no
	/// idle timer on it.
	///
	/// The probe interval defaults to 3/10 of the timeout (see [`Limits::ping_interval`]).
	/// QMux01+ sends `QX_PING` up to an eighth early and marks a silent peer stale after two
	/// full intervals. QMux00 WebSocket sessions send WebSocket Pings at that probe
	/// interval and close after this long without a frame. With neither side's timeout, no
	/// configured interval, and [`rtt_interval`](Config::rtt_interval) off, nothing probes, so a server that sleeps between messages stays asleep;
	/// behind a proxy with its own idle limit (Cloudflare's is about 100s), expect it to close a
	/// quiet session instead.
	pub idle_timeout: Option<Duration>,
	/// Maximum QMux Record size in bytes (draft-01+), at least the default. Default: 16382.
	pub max_record_size: u64,

	/// Largest DATAGRAM *frame* (RFC 9221: frame type + length + payload) we
	/// advertise willingness to receive, in bytes; `None` disables datagrams.
	///
	/// This is a frame size, not a payload size: the usable payload is this value less the
	/// per-frame overhead. A datagram must fit within a single record, so this is capped at
	/// [`max_record_size`](Config::max_record_size). Datagrams are a record-framed-draft
	/// feature (QMux01+), so this is ignored on QMux00. Default: 16382 bytes.
	pub max_datagram_frame_size: Option<u64>,

	/// How long the handshake may take, or `None` to wait indefinitely: the wait for the
	/// peer's transport parameters, and before it the TLS handshake or WebSocket upgrade
	/// that the `tls` and `ws` builders run, which share the one deadline. Bounds it so a
	/// peer that stalls mid-handshake or never sends its parameters can't hang establishment
	/// forever. Zero is refused. Default: 10s.
	pub handshake_timeout: Option<Duration>,

	/// How often to send a `QX_PING` request purely to measure round-trip time, or `None`
	/// to disable RTT probes. They can fire up to an eighth of the interval early. Zero is refused.
	///
	/// Separate from the keep-alive ping, which is activity-gated and so never fires while
	/// an application is actively sending. Only the record-framed drafts (QMux01+) carry
	/// `QX_PING`. Default: 1s.
	pub rtt_interval: Option<Duration>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			version: Version::QMux02,
			protocol: Protocol::None,
			limits: Limits::default(),
			idle_timeout: Some(Duration::from_secs(30)),
			max_record_size: DEFAULT_MAX_RECORD_SIZE,
			// Fill a full record by default; the record layer bounds the size.
			max_datagram_frame_size: Some(DEFAULT_MAX_RECORD_SIZE),
			handshake_timeout: Some(Duration::from_secs(10)),
			rtt_interval: Some(Duration::from_secs(1)),
		}
	}
}

impl Config {
	/// Create a config with default flow control values and no application
	/// protocol. Set [`Config::protocol`] to negotiate one.
	pub fn new(version: Version) -> Self {
		Self {
			version,
			..Default::default()
		}
	}

	/// This config with the out-of-band negotiation's outcome applied.
	#[cfg(feature = "native")]
	pub(crate) fn with_negotiated(self, version: Version, protocol: Option<String>) -> Self {
		Self {
			version,
			protocol: match protocol {
				Some(name) => Protocol::Negotiated(name),
				None => Protocol::None,
			},
			..self
		}
	}

	/// The protocol reported before any in-band negotiation.
	pub(crate) fn negotiated_protocol(&self) -> Option<String> {
		match &self.protocol {
			Protocol::Negotiated(name) => Some(name.clone()),
			Protocol::None | Protocol::Negotiate(_) => None,
		}
	}

	/// When the handshake must finish, if it is bounded: the transport's own handshake, such as
	/// TLS or a WebSocket upgrade, and the wait for the peer's parameters share it
	///
	/// Refuses a zero timeout here, before the transport's own handshake starts, as
	/// [`to_mux`](Self::to_mux) does for the wait on the peer's parameters.
	#[cfg(feature = "native")]
	pub(crate) fn handshake_deadline(&self) -> Result<Option<Instant>, crate::Error> {
		match self.handshake_timeout {
			Some(timeout) if timeout.is_zero() => Err(crate::Error::InvalidConfig("zero handshake_timeout")),
			timeout => Ok(timeout.map(|timeout| kio::clock::now().saturating_add(timeout))),
		}
	}

	/// This config with only what is left of `deadline` to wait for the peer's parameters,
	/// failing as [`Error::HandshakeTimeout`](crate::Error::HandshakeTimeout) once none is left
	#[cfg(feature = "native")]
	pub(crate) fn until(mut self, deadline: Option<Instant>) -> Result<Self, crate::Error> {
		if let Some(deadline) = deadline {
			let left = deadline.saturating_duration_since(kio::clock::now());
			if left.is_zero() {
				return Err(crate::Error::HandshakeTimeout);
			}
			self.handshake_timeout = Some(left);
		}
		Ok(self)
	}

	/// Refuse this config if any of the `offered` wire-format ALPNs would, before the peer
	/// picks one
	#[cfg(feature = "native")]
	pub(crate) fn check_offered(&self, offered: &[String]) -> Result<(), crate::Error> {
		for alpn in offered {
			let (version, _) = crate::alpn::parse(Some(alpn))?;
			self.clone().with_negotiated(version, None).to_mux()?;
		}
		Ok(())
	}

	/// The connection's settings, refusing a value the wire cannot carry, the peer would
	/// refuse, or that never lets a timer rest
	pub(crate) fn to_mux(&self) -> Result<mux::Config, crate::Error> {
		fn varint(value: u64) -> Result<VarInt, crate::Error> {
			VarInt::from_u64(value).map_err(|_| crate::Error::InvalidConfig("value exceeds a QUIC varint"))
		}
		if self.max_datagram_frame_size == Some(0) {
			return Err(crate::Error::InvalidConfig("zero max_datagram_frame_size; use None"));
		}
		// `None` is how to disable these; zero would fire on every poll, or fail every handshake
		if self.idle_timeout == Some(Duration::ZERO) {
			return Err(crate::Error::InvalidConfig("zero idle_timeout"));
		}
		if self.rtt_interval == Some(Duration::ZERO) {
			return Err(crate::Error::InvalidConfig("zero rtt_interval"));
		}
		if self.handshake_timeout == Some(Duration::ZERO) {
			return Err(crate::Error::InvalidConfig("zero handshake_timeout"));
		}

		check_limits(&self.limits)?;

		let mut config = mux::Config::default();
		config.version = self.version;
		config.limits = self.limits;
		config.idle_timeout = self.idle_timeout;
		if self.version.uses_records() && self.max_record_size < DEFAULT_MAX_RECORD_SIZE {
			return Err(crate::Error::InvalidConfig("max_record_size below 16382"));
		}
		config.max_record_size = varint(self.max_record_size)?;
		config.max_datagram_frame_size = self.max_datagram_frame_size.map(varint).transpose()?;
		config.handshake_timeout = self.handshake_timeout;
		config.rtt_interval = self.rtt_interval;
		// Only advertise protocols when negotiating in-band; TLS/WS already chose one via
		// ALPN and must not send this parameter.
		config.protocols = match &self.protocol {
			Protocol::Negotiate(list) => Some(list.clone()),
			Protocol::None | Protocol::Negotiated(_) => None,
		};
		Ok(config)
	}
}

/// Refuse limits a peer would refuse, a rate cap (only
/// [`Rate::Unlimited`](kuic::Rate::Unlimited) is accepted), and a receive window that cannot fit
/// the largest unit a moq-net session assembles: incomplete messages hold leased credit, so a
/// smaller one could stall the session.
pub(crate) fn check_limits(limits: &Limits) -> Result<(), crate::Error> {
	limits.validate()?;
	let capped = |rate: Option<kuic::Rate>| matches!(rate, Some(kuic::Rate::BytesPerSecond(_)));
	if capped(limits.receive_rate) || capped(limits.send_rate) {
		return Err(crate::Error::InvalidConfig("use Session::pacer for rate caps"));
	}
	if let Some(window) = limits.receive_window
		&& window.get() < moq_net::transport::MIN_RECEIVE_WINDOW
	{
		return Err(crate::Error::ReceiveWindowTooSmall(
			moq_net::transport::MIN_RECEIVE_WINDOW,
		));
	}
	Ok(())
}

/// Run one step of a handshake bounded by `deadline`, failing as
/// [`Error::HandshakeTimeout`](crate::Error::HandshakeTimeout) once it passes
#[cfg(feature = "native")]
pub(crate) async fn within<F: IntoFuture>(deadline: Option<Instant>, step: F) -> Result<F::Output, crate::Error> {
	match deadline {
		Some(deadline) => kio::clock::timeout_at(deadline, step)
			.await
			.map_err(|_| crate::Error::HandshakeTimeout),
		None => Ok(step.await),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn record_size_below_the_minimum_is_refused() {
		for &version in Version::ALL {
			let config = Config {
				max_record_size: DEFAULT_MAX_RECORD_SIZE - 1,
				..Config::new(version)
			};
			assert_eq!(config.to_mux().is_err(), version.uses_records(), "{version:?}");
		}
	}

	#[test]
	fn datagrams_are_disabled_explicitly() {
		let disabled = Config {
			max_datagram_frame_size: None,
			..Config::default()
		};
		assert!(disabled.to_mux().unwrap().max_datagram_frame_size.is_none());
		let zero = Config {
			max_datagram_frame_size: Some(0),
			..Config::default()
		};
		assert!(matches!(zero.to_mux(), Err(crate::Error::InvalidConfig(_))));
	}

	#[test]
	fn zero_timers_are_refused() {
		let idle = Config {
			idle_timeout: Some(Duration::ZERO),
			..Config::default()
		};
		assert!(matches!(idle.to_mux(), Err(crate::Error::InvalidConfig(_))));
		let rtt = Config {
			rtt_interval: Some(Duration::ZERO),
			..Config::default()
		};
		assert!(matches!(rtt.to_mux(), Err(crate::Error::InvalidConfig(_))));
		let handshake = Config {
			handshake_timeout: Some(Duration::ZERO),
			..Config::default()
		};
		assert!(matches!(handshake.to_mux(), Err(crate::Error::InvalidConfig(_))));
	}

	/// Incomplete messages hold leased credit, so a window that cannot fit the largest unit is
	/// refused rather than left to stall.
	#[test]
	fn a_receive_window_below_the_largest_unit_is_refused() {
		let min = moq_net::transport::MIN_RECEIVE_WINDOW;
		let mut config = Config::default();
		config.limits.receive_window = std::num::NonZeroU64::new(min - 1);
		assert!(matches!(
			config.to_mux(),
			Err(crate::Error::ReceiveWindowTooSmall(got)) if got == min
		));
		config.limits.receive_window = std::num::NonZeroU64::new(min);
		assert!(config.to_mux().is_ok());
	}

	/// A rate cap is refused at construction as `Session::set_limits` refuses
	/// it later, while an explicit "no cap" is fine.
	#[test]
	fn a_rate_cap_is_refused() {
		let cap = Some(kuic::Rate::BytesPerSecond(std::num::NonZeroU64::new(1000).unwrap()));
		let mut config = Config::default();
		config.limits.send_rate = cap;
		assert!(matches!(config.to_mux(), Err(crate::Error::InvalidConfig(_))));
		config.limits.send_rate = None;
		config.limits.receive_rate = cap;
		assert!(matches!(config.to_mux(), Err(crate::Error::InvalidConfig(_))));
		config.limits.receive_rate = Some(kuic::Rate::Unlimited);
		config.limits.send_rate = Some(kuic::Rate::Unlimited);
		assert!(config.to_mux().is_ok());
	}

	#[test]
	fn limits_a_peer_would_refuse_are_refused() {
		let mut over = Config::default();
		over.limits.max_streams = std::num::NonZeroU64::new((1 << 60) + 1);
		assert!(matches!(over.to_mux(), Err(crate::Error::Limits(_))));
	}
}
