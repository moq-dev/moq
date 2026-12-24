//! Parameters governing the core QUIC state machine, the same for either role

use std::{
	fmt,
	num::{NonZeroU8, NonZeroU32, NonZeroU64},
	sync::Arc,
};

use crate::{ConfigError, Duration, INITIAL_MTU, Limits, VarInt, congestion, connection::qlog::QlogSink};

pub(crate) mod ack_frequency;
pub mod datagram;
pub(crate) mod mtu;
pub mod qlog;

/// The expected round trip time the default windows are tuned for, in milliseconds
const EXPECTED_RTT: u32 = 100;
/// The per-stream bandwidth the default windows are tuned for, in bytes per second
const MAX_STREAM_BANDWIDTH: u32 = 12500 * 1000;
/// The per-stream window that avoids pipeline stalls at [`MAX_STREAM_BANDWIDTH`]
const STREAM_RWND: u32 = MAX_STREAM_BANDWIDTH / 1000 * EXPECTED_RTT;

/// The stream limit [`Limits::max_streams`] defaults to
const MAX_STREAMS: u64 = 100;

/// The connection-wide window [`Limits::receive_window`] defaults to, bounding what one peer can
/// make us buffer across all of its streams: the same as moq-tokio's and moq-uring's
const RECEIVE_WINDOW: u64 = 4 << 20;

/// Which directions to advertise for QUIC address discovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AddressDiscovery {
	/// Send observations as a server and receive them as a client.
	#[default]
	Auto,
	/// Omit the extension, for example behind a source NAT that hides peer addresses.
	Off,
	/// Report the peer's address after validation.
	Send,
	/// Request reports of our address.
	Receive,
	/// Send and request reports.
	Both,
}

/// Parameters governing the core QUIC state machine
///
/// Default values should be suitable for most internet applications.
///
/// In some cases, performance or resource requirements can be improved by tuning these values to
/// suit a particular application and/or network connection. In particular, data window sizes can be
/// tuned for a particular expected round trip time, link capacity, and memory availability. Tuning
/// for higher bandwidths and latencies increases worst-case memory consumption, but does not impair
/// performance at lower bandwidths and latencies. The default configuration is tuned for a 100Mbps
/// link with a 100ms round trip time.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// Flow-control windows, stream counts, and the PING interval
	///
	/// Each `None` takes its default: 100 streams of each direction, a 1.25 MB window per
	/// stream, a 4 MiB connection window, 10 MB of outgoing data held until acknowledged, and a PING
	/// interval derived from the effective idle timeout.
	///
	/// Worst-case memory use is directly proportional to `max_streams * stream_receive_window`,
	/// with an upper bound proportional to `receive_window`.
	pub limits: Limits,

	/// Maximum duration of inactivity to accept before timing out the connection, or `None` for
	/// no timeout
	///
	/// The true idle timeout is the minimum of this and the peer's own. Must be at least a
	/// millisecond and fit a QUIC varint in milliseconds, since the wire's zero means none. Defaults to 30 seconds, as
	/// RFC 9308 section 3.2 recommends.
	///
	/// An established connection's closing period lasts no longer than this either, or than
	/// [`handshake_timeout`](Self::handshake_timeout) with no idle timeout.
	///
	/// **WARNING**: If a peer or its network path malfunctions or acts maliciously, an infinite
	/// idle timeout can result in permanently hung futures!
	pub idle_timeout: Option<Duration>,

	/// Maximum duration of inactivity to accept before abandoning a handshake
	///
	/// Used in place of [`idle_timeout`](Self::idle_timeout) until the handshake completes, so a
	/// short idle timeout meant to detect a dead peer quickly does not also cut a handshake off
	/// after a single probe. It applies whether the idle timeout is shorter, longer, or disabled,
	/// and whatever idle timeout the peer advertises. Defaults to 30 seconds, the default idle
	/// timeout: under heavy loss a client backs its probes off past 10 seconds, and a half-open
	/// handshake costs no more than an idle connection. No probe timeout extends it, and a
	/// connection closed before its handshake completes is forgotten within it too.
	pub handshake_timeout: Duration,

	/// Whether to implement fair queuing for send streams having the same priority, on by default
	///
	/// When enabled, connections schedule data from outgoing streams having the same priority in a
	/// round-robin fashion. When disabled, streams are scheduled in the order they are written to.
	/// Higher priority streams always take precedence over lower priority streams.
	///
	/// Disabling fairness can reduce fragmentation and protocol overhead for workloads that use
	/// many small streams.
	pub(crate) send_fairness: bool,

	/// Reordering in packet number space before FACK style loss detection considers a packet
	/// lost, until a late ACK shows the path reorders farther and raises it there, to at most 20.
	/// Should not be less than 3, the default, per RFC 5681.
	pub(crate) packet_threshold: u32,

	/// Maximum reordering in time space before time based loss detection considers a packet lost,
	/// as a factor of RTT. Defaults to 9/8.
	pub(crate) time_threshold: f32,

	/// The RTT used before an RTT sample is taken, 100ms by default.
	///
	/// RFC 9002 recommends 333ms, which leaves a client whose first Initial is lost waiting 999ms
	/// for its first probe; 100ms, as Chrome's QUICHE uses, probes at 300ms. A path slower than
	/// that costs one duplicate Initial before its first RTT sample.
	pub(crate) initial_rtt: Duration,

	/// Number of consecutive PTOs after which the network is considered to be experiencing
	/// persistent congestion, 3 by default
	pub(crate) persistent_congestion_threshold: u32,

	/// The maximum UDP payload size to use before running MTU discovery
	///
	/// Must be at least 1200, the default, which is known to be safe for typical internet
	/// applications. Larger values are more efficient, but increase the risk of packet loss due to
	/// exceeding the network path's IP MTU. If the provided value is higher than what the network
	/// path actually supports, packet loss will eventually trigger black hole detection and bring
	/// it down to 1200.
	pub(crate) initial_mtu: u16,

	/// The maximum UDP payload size guaranteed to be supported by the network
	///
	/// Must be at least 1200, the default. A larger [`initial_mtu`](Self::initial_mtu) starts
	/// there instead.
	///
	/// Client Initial datagrams and ack-eliciting server Initial datagrams are padded to at least
	/// this size, subject to the peer's maximum UDP payload size.
	///
	/// Real-world MTUs can vary according to ISP, VPN, and properties of intermediate network links
	/// outside of either endpoint's control. If this value exceeds what the network path supports,
	/// connections may fail to be established because Initial datagrams cannot be delivered. Prefer
	/// [`initial_mtu`](Self::initial_mtu) together with [`mtu_discovery`](Self::mtu_discovery) to set a maximum UDP
	/// payload size that robustly adapts to the network.
	pub(crate) min_mtu: u16,

	/// Pad UDP datagrams carrying application data to current maximum UDP payload size, off by
	/// default
	///
	/// UDP datagrams containing loss probes are exempt from padding. Enabling this helps mitigate
	/// traffic analysis by network observers, but it increases bandwidth usage.
	pub(crate) pad_to_mtu: bool,

	/// Whether to probe the path for a larger UDP payload size.
	///
	/// Defaults to `true`. When disabled, connections start with a 1200-byte UDP payload limit.
	pub mtu_discovery: bool,

	/// Longest to hold back acknowledging an ACK-eliciting packet, which the peer adds to its
	/// probe timeout, 50 ms by default
	///
	/// Advertised in whole milliseconds as the `max_ack_delay` transport parameter, and the ACK
	/// timer runs on the same truncated value. Must be at least 1 ms, the `min_ack_delay` this
	/// side advertises, and under 16384 ms (RFC 9000 section 18.2). Once half of it has passed,
	/// the pending ACK rides at the front of the next outgoing packet instead of waiting for
	/// room left behind its STREAM frames. A peer's ACK_FREQUENCY frame overrides it.
	pub max_ack_delay: Duration,

	/// Test override for acknowledgement frequency, or `None` (the default) to adapt to the
	/// data path's congestion window after initial Startup
	///
	/// Ignored if the peer does not support the acknowledgement frequency QUIC extension. The
	/// local side always supports the extension.
	pub(crate) ack_frequency: Option<ack_frequency::Config>,

	/// The most receive timestamps to ask the peer for in each ACK, or `None` (the default) to ask
	/// for none
	///
	/// Only a peer that supports draft-ietf-quic-receive-ts sends them, and then only for 1-RTT
	/// packets, as space in its ACKs allows. Whatever this is set to, the local side sends them to
	/// a peer that asks.
	pub receive_timestamps: Option<NonZeroU32>,

	/// How to construct each connection's congestion controller, KBR (BBRv3 with an RTT step-down)
	/// by default
	pub congestion: Arc<dyn congestion::Factory + Send + Sync>,

	/// The most paths a connection keeps at once, counting the one the handshake ran on, or `None`
	/// (the default) to refuse multipath ([RFC 10069])
	///
	/// A connection negotiates multipath only when both ends set this, and then runs the many-path
	/// route from authenticated handshake completion on; otherwise it sends exactly what it would
	/// without. It needs non-empty local connection IDs and a TLS provider that protects packets
	/// per path, and a client cannot also ask for receive timestamps. What a peer can make a
	/// connection hold (paths, path IDs, connection IDs, retirements, per-path recovery state)
	/// scales with this limit, whatever the peer sends.
	///
	/// A path holds its slot until it is freed, a few probe timeouts after it is abandoned, and no
	/// slot is kept spare: with every slot held, opening one more fails with
	/// [`Error::Limit`](crate::path::Error::Limit). Set 3 or more to open a replacement path while
	/// an abandoned one drains beside the one that carries data. Crate-private until the public path API
	/// lands: kuic's tests set it, and its benches through `fuzz::set_max_paths`, under the `fuzz`
	/// and private `_multipath` features.
	///
	/// [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069
	pub(crate) max_paths: Option<NonZeroU8>,

	/// How this endpoint exchanges peer address observations.
	pub address_discovery: AddressDiscovery,

	/// How unreliable datagrams are buffered
	pub datagram: datagram::Config,

	/// Maximum quantity of out-of-order crypto layer data to buffer, 16 KiB by default
	pub(crate) crypto_buffer_size: usize,

	/// Whether the implementation is permitted to set the spin bit, on by default
	///
	/// This allows passive observers to easily judge the round trip time of a connection, which can
	/// be useful for network administration but sacrifices a small amount of privacy.
	pub(crate) allow_spin: bool,

	/// Whether to use "Generic Segmentation Offload" to accelerate transmits, when supported by
	/// the environment, on by default
	///
	/// GSO dramatically reduces CPU consumption when sending large numbers of packets with the same
	/// headers, such as when transmitting bulk data on a connection. However, it is not supported
	/// by all network interface drivers or packet inspection tools. The UDP driver may
	/// disable GSO automatically when unavailable, but this can lead to spurious packet loss at
	/// startup, temporarily degrading performance.
	pub segmentation_offload: bool,

	/// Where to write qlog traces, or `None` (the default) to write none
	pub qlog: Option<qlog::Stream>,

	/// Whether to advertise support for receiving RESET_STREAM_AT
	pub(crate) reset_stream_at: bool,

	/// Whether to force every packet number to be used
	///
	/// By default, packet numbers are occasionally skipped to ensure peers aren't ACKing packets
	/// before they see them.
	#[cfg(test)]
	pub(crate) deterministic_packet_numbers: bool,

	/// How far a packet number may run past the largest the peer acknowledged before the
	/// connection closes, lowered so tests reach it
	#[cfg(test)]
	pub(crate) max_unacked_distance: u64,

	/// Build each connection on the many-path route from the start, rather than moving it there as
	/// the handshake completes, for the test that checks both send the same
	#[cfg(test)]
	pub(crate) many_route: bool,
}

impl Config {
	/// Refuse what a peer would reject or the state machine cannot honor
	///
	/// Endpoints call this on every config they are handed, so call it only to fail earlier.
	pub fn validate(&self) -> Result<(), ConfigError> {
		self.limits.validate()?;
		if self
			.idle_timeout
			.is_some_and(|timeout| timeout.as_millis() == 0 || VarInt::try_from(timeout.as_millis()).is_err())
		{
			return Err(ConfigError::IdleTimeout);
		}
		if !(1..MAX_ACK_DELAY_LIMIT_MS).contains(&self.max_ack_delay.as_millis()) {
			return Err(ConfigError::MaxAckDelay);
		}
		Ok(())
	}

	/// The `max_ack_delay` transport parameter, in whole milliseconds
	pub(crate) fn max_ack_delay_millis(&self) -> VarInt {
		VarInt::try_from(self.max_ack_delay.as_millis()).expect("validated")
	}

	/// How long the ACK timer holds back an acknowledgement: what the transport parameter
	/// advertises, so the peer's probe timeout never fires before it
	pub(crate) fn local_max_ack_delay(&self) -> Duration {
		Duration::from_millis(self.max_ack_delay_millis().into_inner())
	}

	/// The stream limit for each direction
	pub(crate) fn max_streams(&self) -> VarInt {
		varint(self.limits.max_streams, MAX_STREAMS)
	}

	/// The receive window for each stream
	pub(crate) fn stream_receive_window(&self) -> VarInt {
		varint(self.limits.stream_receive_window, STREAM_RWND.into())
	}

	/// The receive window each bidirectional stream starts with
	pub(crate) fn initial_bidi_window(&self) -> VarInt {
		let window = self.stream_receive_window();
		varint(self.limits.initial_bidi_window, window.into_inner()).min(window)
	}

	/// The receive window across every stream
	pub(crate) fn receive_window(&self) -> VarInt {
		varint(self.limits.receive_window, RECEIVE_WINDOW)
	}

	/// The outgoing data to hold until acknowledged, across every stream
	pub(crate) fn send_window(&self) -> u64 {
		self.limits
			.send_window
			.map_or(8 * u64::from(STREAM_RWND), NonZeroU64::get)
	}

	/// The idle timeout as the transport parameter carries it, in milliseconds
	pub(crate) fn max_idle_timeout(&self) -> Option<VarInt> {
		let timeout = self.idle_timeout?;
		Some(VarInt::try_from(timeout.as_millis()).expect("validated"))
	}

	pub(crate) fn get_initial_mtu(&self) -> u16 {
		self.initial_mtu.max(self.min_mtu)
	}

	pub(crate) fn qlog_sink(&self) -> QlogSink {
		self.qlog.clone().into()
	}
}

/// The interval a connection probes an unheard peer at
///
/// `configured` is [`Limits::ping_interval`] and `idle_timeout` the effective idle timeout
/// (RFC 9000 section 10.1): the smaller of both peers' `max_idle_timeout`, no less than three
/// probe timeouts on QUIC and a second on QMux. The derived interval
/// is 3/10 of it, so a lost PING and its probe land before either peer times out, and it follows
/// a peer that advertises a shorter timeout than ours. Without an idle timeout it uses the
/// default idle timeout instead. A configured interval wins, for a NAT binding that lives
/// shorter than the idle timeout, except one no shorter than the effective idle timeout,
/// which could never keep the connection up.
pub fn ping_interval(configured: Option<Duration>, idle_timeout: Option<Duration>) -> Duration {
	// 3/10 leaves a lost PING room for another and its probe retransmits.
	let derived = (idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT) * 3 / 10).max(Duration::from_nanos(1));
	match configured {
		Some(interval) if idle_timeout.is_none_or(|timeout| interval < timeout) => interval,
		_ => derived,
	}
}

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The default [`Config::max_ack_delay`]
const DEFAULT_MAX_ACK_DELAY: Duration = Duration::from_millis(50);

/// The exclusive upper bound on `max_ack_delay` in milliseconds (RFC 9000 section 18.2)
const MAX_ACK_DELAY_LIMIT_MS: u128 = 1 << 14;

/// The path limit every test config starts from: `KUIC_TEST_MAX_PATHS`, or none
#[cfg(test)]
fn test_max_paths() -> Option<NonZeroU8> {
	static MAX_PATHS: std::sync::LazyLock<Option<NonZeroU8>> = std::sync::LazyLock::new(|| {
		std::env::var("KUIC_TEST_MAX_PATHS")
			.ok()
			.map(|paths| paths.parse().expect("KUIC_TEST_MAX_PATHS is a path count"))
	});
	*MAX_PATHS
}

/// A limit on the wire, or its default when unset
fn varint(limit: Option<NonZeroU64>, default: u64) -> VarInt {
	VarInt::from_u64(limit.map_or(default, NonZeroU64::get)).expect("validated")
}

impl Default for Config {
	fn default() -> Self {
		Self {
			limits: Limits::default(),
			idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
			handshake_timeout: DEFAULT_IDLE_TIMEOUT,
			send_fairness: true,

			packet_threshold: 3,
			time_threshold: 9.0 / 8.0,
			// Not RFC 9002's 333ms: see the field. Distinct from EXPECTED_RTT, which tunes windows.
			initial_rtt: Duration::from_millis(100),
			persistent_congestion_threshold: 3,
			initial_mtu: INITIAL_MTU,
			min_mtu: INITIAL_MTU,
			pad_to_mtu: false,
			mtu_discovery: true,
			max_ack_delay: DEFAULT_MAX_ACK_DELAY,
			ack_frequency: None,
			receive_timestamps: None,

			congestion: Arc::new(congestion::bbr3::Config::kbr()),
			#[cfg(not(test))]
			max_paths: None,
			// The suite runs a second time with both ends negotiating multipath (`just rs
			// kuic-many`), so each test that does not set it also runs the many-path route
			#[cfg(test)]
			max_paths: test_max_paths(),
			address_discovery: AddressDiscovery::Auto,

			datagram: datagram::Config {
				receive_buffer: Some(STREAM_RWND as usize),
				send_buffer: 1024 * 1024,
			},
			crypto_buffer_size: 16 * 1024,
			allow_spin: true,
			segmentation_offload: true,
			qlog: None,

			reset_stream_at: true,
			#[cfg(test)]
			deterministic_packet_numbers: false,
			#[cfg(test)]
			max_unacked_distance: crate::packet::MAX_UNACKED_DISTANCE,
			#[cfg(test)]
			many_route: false,
		}
	}
}

impl fmt::Debug for Config {
	fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
		let Self {
			limits,
			idle_timeout,
			handshake_timeout,
			send_fairness,
			packet_threshold,
			time_threshold,
			initial_rtt,
			persistent_congestion_threshold,
			initial_mtu,
			min_mtu,
			pad_to_mtu,
			mtu_discovery,
			max_ack_delay,
			ack_frequency,
			receive_timestamps,
			congestion: _,
			max_paths,
			address_discovery,
			datagram,
			crypto_buffer_size,
			allow_spin,
			segmentation_offload,
			qlog,
			reset_stream_at,
			#[cfg(test)]
				deterministic_packet_numbers: _,
			#[cfg(test)]
				max_unacked_distance: _,
			#[cfg(test)]
				many_route: _,
		} = self;
		fmt.debug_struct("Config")
			.field("limits", limits)
			.field("idle_timeout", idle_timeout)
			.field("handshake_timeout", handshake_timeout)
			.field("send_fairness", send_fairness)
			.field("packet_threshold", packet_threshold)
			.field("time_threshold", time_threshold)
			.field("initial_rtt", initial_rtt)
			.field("persistent_congestion_threshold", persistent_congestion_threshold)
			.field("initial_mtu", initial_mtu)
			.field("min_mtu", min_mtu)
			.field("pad_to_mtu", pad_to_mtu)
			.field("mtu_discovery", mtu_discovery)
			.field("max_ack_delay", max_ack_delay)
			.field("ack_frequency", ack_frequency)
			.field("receive_timestamps", receive_timestamps)
			// congestion not debug
			.field("max_paths", max_paths)
			.field("address_discovery", address_discovery)
			.field("datagram", datagram)
			.field("crypto_buffer_size", crypto_buffer_size)
			.field("allow_spin", allow_spin)
			.field("segmentation_offload", segmentation_offload)
			.field("reset_stream_at", reset_stream_at)
			.field("qlog", &qlog.is_some())
			.finish_non_exhaustive()
	}
}

#[cfg(test)]
mod test;
