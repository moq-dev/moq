//! Uniform interface to send and receive UDP packets with advanced features useful for QUIC
//!
//! A hard fork of [quinn-udp](https://github.com/quinn-rs/quinn); all credit goes to the quinn
//! developers. See `rs/kuic/README.md` for the upstream commit and carried changes.
//!
//! This module exposes kernel UDP stack features available on most modern systems which are required
//! for an efficient and conformant QUIC implementation. As of this writing, these are not available
//! in std or major async runtimes, and their niche character and complexity are a barrier to adding
//! them.
//!
//! Exposed features include:
//!
//! - Segmentation offload for bulk send and receive operations, reducing CPU load.
//! - Reporting the exact destination address of received packets and specifying explicit source
//!   addresses for sent packets, allowing responses to be sent from the address that the peer
//!   expects when there are multiple possibilities. This is common when bound to a wildcard address
//!   in IPv6 due to [RFC 8981] temporary addresses.
//! - [Explicit Congestion Notification], which is required by QUIC to prevent packet loss and reduce
//!   latency on congested links when supported by the network path.
//! - Disabled IP-layer fragmentation, which allows the true physical MTU to be detected and reduces
//!   risk of QUIC packet loss.
//!
//! Some features are unavailable in some environments. This can be due to an outdated operating
//! system or drivers. Some operating systems may not implement desired features at all, or may not
//! yet be supported by the module. When support is unavailable, functionality will gracefully
//! degrade.
//!
//! [RFC 8981]: https://www.rfc-editor.org/rfc/rfc8981.html
//! [Explicit Congestion Notification]: https://www.rfc-editor.org/rfc/rfc3168.html
#![warn(unreachable_pub)]
#![warn(clippy::use_self)]

use core::time::Duration;
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(windows)]
use std::os::windows::io::AsSocket;
use std::{
	io,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock;

#[cfg(any(unix, windows))]
mod cmsg;

#[cfg(unix)]
#[path = "unix.rs"]
mod imp;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;

// The control-message walk's fuzz target. Linux only, where the fuzzer runs, and 64-bit, which the
// reference model's struct layouts assume.
#[cfg(all(any(test, feature = "_fuzz"), target_os = "linux", target_pointer_width = "64"))]
pub mod fuzz;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[expect(
	unused_imports,
	reason = "kuic-sock always logs through `tracing`, so quinn-udp's `log` and no-op backends are not carried"
)]
mod log {
	pub(crate) use tracing::{debug, error, info, trace, warn};
}

pub use imp::UdpSocketState;

/// Number of UDP packets to send/receive at a time
pub const BATCH_SIZE: usize = imp::BATCH_SIZE;

/// Metadata for a single buffer filled with bytes received from the network
///
/// This associated buffer can contain one or more datagrams, see [`stride`].
///
/// [`stride`]: RecvMeta::stride
#[derive(Debug, Copy, Clone)]
#[non_exhaustive]
pub struct RecvMeta {
	/// The source address of the datagram(s) contained in the buffer
	///
	/// On Unix, an IPv6 socket reports an IPv4 sender as IPv4-mapped.
	pub addr: SocketAddr,
	/// The number of bytes the associated buffer has
	pub len: usize,
	/// The size of a single datagram in the associated buffer
	///
	/// When GRO (Generic Receive Offload) is used this indicates the size of a single
	/// datagram inside the buffer. If the buffer is larger, that is if [`len`] is greater
	/// then this value, then the individual datagrams contained have their boundaries at
	/// `stride` increments from the start. The last datagram could be smaller than
	/// `stride`.
	///
	/// [`len`]: RecvMeta::len
	pub stride: usize,
	/// The Explicit Congestion Notification bits for the datagram(s) in the buffer
	pub ecn: Option<EcnCodepoint>,
	/// The destination IP address which was encoded in this datagram
	///
	/// Populated on platforms: Windows, Linux, Android (API level > 25),
	/// FreeBSD, OpenBSD, NetBSD, macOS, and iOS.
	/// On Windows, an IPv4-mapped sender in [`Self::addr`] also has an IPv4-mapped
	/// destination. Use [`IpAddr::to_canonical`] to compare it with an IPv4 address.
	pub dst_ip: Option<IpAddr>,
	/// The interface index of the interface on which the datagram was received
	pub interface_index: Option<u32>,
	/// Kernel receive timestamp as Unix epoch
	///
	/// Populated on platforms: Linux, Android.
	pub timestamp: Option<Duration>,
}

impl Default for RecvMeta {
	/// Constructs a value with arbitrary fields, intended to be overwritten
	fn default() -> Self {
		Self {
			addr: SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0),
			len: 0,
			stride: 0,
			ecn: None,
			dst_ip: None,
			interface_index: None,
			timestamp: None,
		}
	}
}

/// An outgoing packet
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Transmit<'a> {
	/// The socket this datagram should be sent to
	pub destination: SocketAddr,
	/// Explicit congestion notification bits to set on the packet
	pub ecn: Option<EcnCodepoint>,
	/// Contents of the datagram
	pub contents: &'a [u8],
	/// The segment size if this transmission contains multiple datagrams.
	/// This is `None` if the transmit only contains a single datagram
	pub segment_size: Option<usize>,
	/// Optional source IP address for the datagram
	pub src_ip: Option<IpAddr>,
	/// Nonzero egress interface index, in the same namespace as [`RecvMeta::interface_index`].
	/// `None` lets the kernel choose. Can be set independently of [`Self::src_ip`] on
	/// sockets supporting `IP_PKTINFO` or `IPV6_PKTINFO`. When setting both, use a
	/// source of the destination's IP family (IPv4-mapped IPv6 counts as IPv4).
	pub interface_index: Option<u32>,
}

impl<'a> Transmit<'a> {
	/// Send one datagram without ECN, letting the kernel choose the source and interface.
	pub fn new(destination: SocketAddr, contents: &'a [u8]) -> Self {
		Self {
			destination,
			contents,
			ecn: None,
			segment_size: None,
			src_ip: None,
			interface_index: None,
		}
	}

	/// An interface alone still needs a packet-info message. Use the destination's wire
	/// family and leave the source address unspecified for the kernel to select.
	fn packet_info(&self) -> io::Result<Option<(IpAddr, u32)>> {
		let Some(index) = self.interface_index else {
			return Ok(self.src_ip.map(|ip| (ip, 0)));
		};
		if index == 0 {
			// Zero is the kernel sentinel for an unspecified interface, requested with None.
			return Err(io::ErrorKind::InvalidInput.into());
		}
		let dst = self.destination.ip().to_canonical();
		let ip = match self.src_ip.map(|ip| ip.to_canonical()) {
			// Linux silently ignores packet info of the wrong family, including its index.
			Some(ip) if ip.is_ipv4() != dst.is_ipv4() => return Err(io::ErrorKind::InvalidInput.into()),
			Some(ip) => ip,
			None if dst.is_ipv4() => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
			None => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
		};
		Ok(Some((ip, index)))
	}

	/// Computes the effective segment-size of the packet.
	///
	/// Some (older) network drivers don't like being told to do GSO even if
	/// there is effectively only a single segment.
	/// (i.e. `segment_size == contents.len()`)
	/// Additionally, a `segment_size` that is greater than the content also
	/// means there is effectively only a single segment.
	/// This case is actually quite common when splitting up a prepared GSO batch
	/// again after GSO has been disabled because the last datagram in a GSO
	/// batch is allowed to be smaller than the segment size.
	fn effective_segment_size(&self) -> Option<usize> {
		match self.segment_size? {
			size if size >= self.contents.len() => None,
			size => Some(size),
		}
	}
}

pub(crate) fn validate_segment_size(size: Option<usize>) -> io::Result<()> {
	if size.is_some_and(|size| size == 0 || size > usize::from(u16::MAX)) {
		return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid UDP segment size"));
	}
	Ok(())
}

/// Returns true if the given I/O error corresponds to a message size error
///
/// Useful, for example, after invoking `std::io::Error::last_os_error()`
/// to check if the last OS error was a message size error
/// (EMSGSIZE on Unix, WSAEMSGSIZE on Windows).
///
/// Note: EMSGSIZE's value is not standardized across OSes (90 on Linux,
/// 40 on macOS/iOS/BSD; on Windows, `io::Error::raw_os_error()` returns
/// the Winsock error WSAEMSGSIZE (10040) via `GetLastError()`, which is
/// distinct from the MSVCRT `errno.h` EMSGSIZE value of 115, which is
/// never actually populated by socket operations).
pub fn is_msg_size_err(err: &io::Error) -> bool {
	#[cfg(unix)]
	{
		err.raw_os_error() == Some(libc::EMSGSIZE)
	}
	#[cfg(windows)]
	{
		err.raw_os_error() == Some(WinSock::WSAEMSGSIZE)
	}
}

/// Returns true if the given send error means the local stack has no way to reach the destination
///
/// Most send errors are transient, so higher layers treat them as packet loss. These are not:
/// there is no route to the address (ENETUNREACH, EHOSTUNREACH) or the interface is down
/// (ENETDOWN), and the Windows `WSAE*` equivalents. Retransmitting cannot fix them, so a
/// connection attempt can give up on that address at once, for example to dial the other address
/// family.
///
/// They are only local for an unconnected socket without `IP_RECVERR`, as `UdpSocketState` sockets
/// are. A `connect`ed socket, or one with `IP_RECVERR`, can report a received ICMP error here
/// instead, which an off-path attacker can forge.
pub fn is_unreachable_err(err: &io::Error) -> bool {
	matches!(
		err.kind(),
		io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkDown
	)
}

/// A borrowed UDP socket
///
/// On Unix, constructible via `From<T: AsFd>`. On Windows, constructible via `From<T:
/// AsSocket>`.
// Wrapper around socket2 to avoid making it a public dependency and incurring stability risk
pub struct UdpSockRef<'a>(socket2::SockRef<'a>);

impl UdpSockRef<'_> {
	/// Configures the socket for non-blocking or blocking operation.
	pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
		self.0.set_nonblocking(nonblocking)
	}
}

#[cfg(unix)]
impl<'s, S> From<&'s S> for UdpSockRef<'s>
where
	S: AsFd,
{
	fn from(socket: &'s S) -> Self {
		Self(socket.into())
	}
}

#[cfg(windows)]
impl<'s, S> From<&'s S> for UdpSockRef<'s>
where
	S: AsSocket,
{
	fn from(socket: &'s S) -> Self {
		Self(socket.into())
	}
}

/// Explicit congestion notification codepoint
#[repr(u8)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum EcnCodepoint {
	/// The ECT(0) codepoint, indicating that an endpoint is ECN-capable
	Ect0 = 0b10,
	/// The ECT(1) codepoint, indicating that an endpoint is ECN-capable
	Ect1 = 0b01,
	/// The CE codepoint, signalling that congestion was experienced
	Ce = 0b11,
}

impl EcnCodepoint {
	/// Create new object from the given bits
	pub fn from_bits(x: u8) -> Option<Self> {
		use EcnCodepoint::*;
		Some(match x & 0b11 {
			0b10 => Ect0,
			0b01 => Ect1,
			0b11 => Ce,
			_ => {
				return None;
			}
		})
	}
}

#[cfg(test)]
mod tests {
	use std::net::Ipv4Addr;

	use super::*;

	#[cfg(unix)]
	#[test]
	fn unreachable_errors_are_only_the_routing_failures() {
		for code in [libc::ENETUNREACH, libc::EHOSTUNREACH, libc::ENETDOWN] {
			let err = io::Error::from_raw_os_error(code);
			assert!(is_unreachable_err(&err), "{err}");
		}
		// Loss, readiness, MTU probes, the GSO fallback, and ICMP noise all stay retryable.
		for code in [
			libc::ENOBUFS,
			libc::EAGAIN,
			libc::EMSGSIZE,
			libc::EINVAL,
			libc::EIO,
			libc::ECONNREFUSED,
		] {
			let err = io::Error::from_raw_os_error(code);
			assert!(!is_unreachable_err(&err), "{err}");
		}
	}

	#[test]
	fn effective_segment_size() {
		assert_eq!(
			validate_segment_size(Some(0)).unwrap_err().kind(),
			io::ErrorKind::InvalidInput
		);
		assert_eq!(
			validate_segment_size(Some(usize::from(u16::MAX) + 1))
				.unwrap_err()
				.kind(),
			io::ErrorKind::InvalidInput
		);
		assert!(validate_segment_size(Some(usize::from(u16::MAX))).is_ok());
		assert_eq!(
			make_transmit(&[0u8; 10], Some(15)).effective_segment_size(),
			None,
			"segment_size > content_len should yield no effective segment_size"
		);
		assert_eq!(
			make_transmit(&[0u8; 10], Some(10)).effective_segment_size(),
			None,
			"segment_size == content_len should yield no effective segment_size"
		);
		assert_eq!(
			make_transmit(&[0u8; 10], None).effective_segment_size(),
			None,
			"no segment_size should yield no effective segment_size"
		);
		assert_eq!(
			make_transmit(&[0u8; 10], Some(5)).effective_segment_size(),
			Some(5),
			"segment_size < content_len should yield effective segment_size"
		);
	}

	fn make_transmit(contents: &[u8], segment_size: Option<usize>) -> Transmit<'_> {
		let mut transmit = Transmit::new((Ipv4Addr::UNSPECIFIED, 1).into(), contents);
		transmit.segment_size = segment_size;
		transmit
	}
}
