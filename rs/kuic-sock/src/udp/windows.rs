use std::{
	io::{self, IoSliceMut},
	mem::{self, MaybeUninit},
	net::{IpAddr, Ipv4Addr, SocketAddr},
	os::windows::io::AsRawSocket,
	ptr,
	sync::{
		Once,
		atomic::{AtomicUsize, Ordering},
	},
};

use libc::{c_int, c_uint};
use windows_sys::Win32::Networking::WinSock;

use crate::udp::{
	EcnCodepoint, RecvMeta, Transmit, UdpSockRef,
	cmsg::{self, CMsgHdr},
	log::{debug, info, warn},
};

#[cfg(test)]
#[path = "windows/test.rs"]
mod test;

/// QUIC-friendly UDP socket for Windows
///
/// Unlike a standard Windows UDP socket, this allows ECN bits to be read and written.
#[derive(Debug)]
pub struct UdpSocketState {
	max_gso_segments: AtomicUsize,
	may_fragment: bool,

	/// Whether the underlying Winsock provider supports IPv4 ECN socket options/control messages.
	///
	/// Some environments (notably Wine/Proton) don't implement IP_RECVECN/IP_ECN.
	/// ECN is best-effort: when unsupported we continue without it.
	ecn_v4_supported: bool,

	/// Whether the underlying Winsock provider supports IPv6 ECN socket options/control messages.
	ecn_v6_supported: bool,

	/// `WSARecvMsg`, resolved for this socket's Winsock provider.
	wsa_recvmsg: WsaRecvMsg,
}

impl UdpSocketState {
	/// Configures `socket` for this platform's offloads and ancillary data and returns its state.
	pub fn new(socket: UdpSockRef<'_>) -> io::Result<Self> {
		assert!(
			CMSG_LEN
				>= WinSock::CMSGHDR::cmsg_space(size_of::<WinSock::IN6_PKTINFO>())
					+ WinSock::CMSGHDR::cmsg_space(size_of::<c_int>())
					+ WinSock::CMSGHDR::cmsg_space(size_of::<u32>())
		);
		assert!(
			align_of::<WinSock::CMSGHDR>() <= align_of::<cmsg::Aligned<[u8; 0]>>(),
			"control message buffers will be misaligned"
		);

		socket.0.set_nonblocking(true)?;
		let info = unsafe {
			get_socket_option::<WinSock::WSAPROTOCOL_INFOW>(&*socket.0, WinSock::SOL_SOCKET, WinSock::SO_PROTOCOL_INFOW)
		}?;
		let family = info.iAddressFamily;
		let is_ipv6 = family == c_int::from(WinSock::AF_INET6);
		let is_dual_stack = is_ipv6 && {
			let v6_only =
				unsafe { get_socket_option::<u32>(&*socket.0, WinSock::IPPROTO_IPV6, WinSock::IPV6_V6ONLY as _) }?;
			v6_only == 0
		};

		// Binding a dual-stack socket to a specific address narrows it to one family.
		// Winsock then rejects the other family's options with WSAEINVAL, even though
		// IPV6_V6ONLY is still off. Before bind, getsockname itself returns WSAEINVAL.
		let (is_ipv4, is_ipv6) = if is_dual_stack {
			match socket.0.local_addr() {
				Ok(local) => {
					let ip = local.as_socket().ok_or(io::ErrorKind::InvalidData)?.ip().to_canonical();
					(ip.is_ipv4() || ip.is_unspecified(), ip.is_ipv6())
				}
				Err(e) if e.raw_os_error() == Some(WinSock::WSAEINVAL) => (true, true),
				Err(e) => return Err(e),
			}
		} else {
			(family == c_int::from(WinSock::AF_INET), is_ipv6)
		};

		// We don't support old versions of Windows that do not enable access to `WSARecvMsg()`
		let wsa_recvmsg = resolve_wsa_recvmsg(&*socket.0).ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::Unsupported,
				"network stack does not support WSARecvMsg function",
			)
		})?;

		let mut state = Self {
			max_gso_segments: AtomicUsize::new(max_gso_segments(&*socket.0)),
			may_fragment: false,
			ecn_v4_supported: true,
			ecn_v6_supported: true,
			wsa_recvmsg,
		};
		state.configure(is_ipv4, is_ipv6, |level, name| {
			set_socket_option(&*socket.0, level, name, OPTION_ON)
		})?;
		Ok(state)
	}

	fn configure(&mut self, ipv4: bool, ipv6: bool, enable: impl Fn(i32, i32) -> io::Result<()>) -> io::Result<()> {
		// Some providers (including Wine) lack DF or ECN. Packet info is still required.
		let optional = |level, name, option: &str| match enable(level, name) {
			Ok(()) => Ok(true),
			Err(e) if unsupported(&e) => {
				debug!("{option} unsupported: {e}");
				Ok(false)
			}
			Err(e) => Err(e),
		};
		if ipv4 {
			self.may_fragment = !optional(WinSock::IPPROTO_IP, WinSock::IP_DONTFRAGMENT, "IP_DONTFRAGMENT")?;
			enable(WinSock::IPPROTO_IP, WinSock::IP_PKTINFO)?;
			self.ecn_v4_supported = optional(WinSock::IPPROTO_IP, WinSock::IP_RECVECN, "IP_RECVECN")?;
		}
		if ipv6 {
			// On a dual-stack socket, both families must prevent fragmentation for MTU discovery.
			self.may_fragment |= !optional(WinSock::IPPROTO_IPV6, WinSock::IPV6_DONTFRAG, "IPV6_DONTFRAG")?;
			enable(WinSock::IPPROTO_IPV6, WinSock::IPV6_PKTINFO)?;
			self.ecn_v6_supported = optional(WinSock::IPPROTO_IPV6, WinSock::IPV6_RECVECN, "IPV6_RECVECN")?;
		}
		Ok(())
	}

	/// Sends a [`Transmit`], splitting a batch if the driver rejects segmentation offload.
	pub fn try_send(&self, socket: UdpSockRef<'_>, transmit: &Transmit<'_>) -> io::Result<()> {
		super::validate_segment_size(transmit.segment_size)?;
		self.send_with(transmit, |t| {
			send(&socket, t, self.ecn_v4_supported, self.ecn_v6_supported)
		})
	}

	fn send_with(
		&self,
		transmit: &Transmit<'_>,
		mut send: impl FnMut(&Transmit<'_>) -> io::Result<()>,
	) -> io::Result<()> {
		let Some(size) = transmit.effective_segment_size() else {
			return send(transmit);
		};
		if size == 0 {
			return Err(io::ErrorKind::InvalidInput.into());
		}
		// Batches prepared before another send disabled USO still need splitting.
		if self.max_gso_segments() > 1 {
			match send(transmit) {
				Err(e) if unsupported(&e) || e.raw_os_error() == Some(WinSock::WSAEINVAL) => {}
				result => return result,
			}
		}
		for (i, contents) in transmit.contents.chunks(size).enumerate() {
			let datagram = Transmit {
				contents,
				segment_size: None,
				..*transmit
			};
			if let Err(e) = send(&datagram) {
				// WouldBlock tells the driver to replay the entire batch, including any
				// prefix we already sent. Report partial failure as loss instead.
				if i > 0 && e.kind() == io::ErrorKind::WouldBlock {
					return Err(io::Error::other(e));
				}
				return Err(e);
			}
			// A stale source IP can also cause WSAEINVAL. Blame USO only once a send works without it.
			if i == 0 && self.max_gso_segments.swap(1, Ordering::Relaxed) > 1 {
				info!("GSO send rejected; halting segmentation offload");
			}
		}
		Ok(())
	}

	/// Receives datagrams into `bufs`, filling one [`RecvMeta`] per message, and returns how many messages arrived.
	pub fn recv(
		&self,
		socket: UdpSockRef<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> io::Result<usize> {
		if bufs.is_empty() || meta.is_empty() {
			return Ok(0);
		}
		// we cannot use [`socket2::MsgHdrMut`] as we do not have access to inner field which holds the WSAMSG
		let mut ctrl_buf = cmsg::Aligned([0; CMSG_LEN]);
		let mut source: WinSock::SOCKADDR_INET = unsafe { mem::zeroed() };
		let mut data = WinSock::WSABUF {
			buf: bufs[0].as_mut_ptr(),
			len: bufs[0].len() as _,
		};

		let ctrl = WinSock::WSABUF {
			buf: ctrl_buf.0.as_mut_ptr(),
			len: ctrl_buf.0.len() as _,
		};

		let mut wsa_msg = WinSock::WSAMSG {
			name: &mut source as *mut _ as *mut _,
			namelen: size_of_val(&source) as _,
			lpBuffers: &mut data,
			Control: ctrl,
			dwBufferCount: 1,
			dwFlags: 0,
		};

		let mut len = 0;
		let rc = unsafe {
			(self.wsa_recvmsg)(
				socket.0.as_raw_socket() as usize,
				&mut wsa_msg,
				&mut len,
				ptr::null_mut(),
				None,
			)
		};
		if rc == -1 {
			let err = io::Error::last_os_error();
			// Winsock fails the call with `WSAEMSGSIZE` when either the payload or the control data
			// was truncated, and sets `MSG_TRUNC` / `MSG_CTRUNC` to say which. Only truncated
			// control data is recoverable: the whole datagram arrived, so keep it below.
			// https://learn.microsoft.com/en-us/windows/win32/api/ws2def/ns-ws2def-wsamsg#remarks
			let truncated = wsa_msg.dwFlags & (WinSock::MSG_TRUNC | WinSock::MSG_CTRUNC);
			if err.raw_os_error() != Some(WinSock::WSAEMSGSIZE) || truncated != WinSock::MSG_CTRUNC {
				return Err(err);
			}
		}

		let (_, addr) = unsafe {
			socket2::SockAddr::try_init(|addr_storage, len| {
				*len = size_of_val(&source) as _;
				ptr::copy_nonoverlapping(&source, addr_storage as _, 1);
				Ok(())
			})?
		};
		let (addr, len) = received_from(&addr, len)?;

		// `MSG_CTRUNC` keeps the datagram with the metadata that fit: losing metadata beats losing
		// the packet. The iterator below stays within the `Control.len` Winsock returned.
		if wsa_msg.dwFlags & WinSock::MSG_CTRUNC != 0 {
			static CTRUNC: Once = Once::new();
			CTRUNC.call_once(|| {
				warn!("control messages truncated to {CMSG_LEN} bytes; some receive metadata is lost");
			});
		}

		// Decode control messages (PKTINFO and ECN)
		let mut ecn_bits = 0;
		let mut dst_ip = None;
		let mut interface_index = None;
		let mut stride = len;

		let cmsg_iter = unsafe { cmsg::Iter::new(&wsa_msg) };
		for cmsg in cmsg_iter {
			const UDP_COALESCED_INFO: i32 = WinSock::UDP_COALESCED_INFO as i32;
			// [header (len)][data][padding(len + sizeof(data))] -> [header][data][padding]
			match (cmsg.cmsg_level, cmsg.cmsg_type) {
				(WinSock::IPPROTO_IP, WinSock::IP_PKTINFO) => {
					if let Some(pktinfo) = unsafe { cmsg.decode::<WinSock::IN_PKTINFO>() } {
						// Addr is stored in big endian format
						let ip4 = Ipv4Addr::from(u32::from_be(unsafe { pktinfo.ipi_addr.S_un.S_addr }));
						// Winsock can return IPv4 packet info alongside a mapped IPv6 peer.
						// Report both ends in the same family so the reply can reuse them.
						dst_ip = Some(if addr.is_ipv6() {
							ip4.to_ipv6_mapped().into()
						} else {
							ip4.into()
						});
						interface_index = Some(pktinfo.ipi_ifindex);
					}
				}
				(WinSock::IPPROTO_IPV6, WinSock::IPV6_PKTINFO) => {
					if let Some(pktinfo) = unsafe { cmsg.decode::<WinSock::IN6_PKTINFO>() } {
						// Addr is stored in big endian format
						dst_ip = Some(IpAddr::from(unsafe { pktinfo.ipi6_addr.u.Byte }));
						interface_index = Some(pktinfo.ipi6_ifindex);
					}
				}
				// ECN is a C integer https://learn.microsoft.com/en-us/windows/win32/winsock/winsock-ecn
				(WinSock::IPPROTO_IP, WinSock::IP_ECN) | (WinSock::IPPROTO_IPV6, WinSock::IPV6_ECN) => {
					if let Some(bits) = unsafe { cmsg.decode::<c_int>() } {
						ecn_bits = bits;
					}
				}
				(WinSock::IPPROTO_UDP, UDP_COALESCED_INFO) => {
					// Has type u32 (aka DWORD) per
					// https://learn.microsoft.com/en-us/windows/win32/winsock/ipproto-udp-socket-options
					// A zero stride would split the payload into empty datagrams forever, so it keeps
					// the datagram's own length.
					if let Some(segment) = unsafe { cmsg.decode::<u32>() }
						&& segment > 0
					{
						stride = segment;
					}
				}
				_ => {}
			}
		}

		meta[0] = RecvMeta {
			len: len as usize,
			stride: stride as usize,
			addr,
			ecn: EcnCodepoint::from_bits(ecn_bits as u8),
			dst_ip,
			interface_index,
			timestamp: None,
		};
		Ok(1)
	}

	/// The maximum amount of segments which can be transmitted if a platform
	/// supports Generic Send Offload (GSO).
	///
	/// This is 1 if the platform doesn't support GSO. Subject to change if errors are detected
	/// while using GSO.
	#[inline]
	pub fn max_gso_segments(&self) -> usize {
		self.max_gso_segments.load(Ordering::Relaxed)
	}

	/// The number of segments to read when GRO is enabled. Used as a factor to
	/// compute the receive buffer size.
	///
	/// Returns 1 if the platform doesn't support GRO.
	#[inline]
	pub fn gro_segments(&self) -> usize {
		// We leave UDP_RECV_MAX_COALESCED_SIZE disabled (quinn-rs/quinn#2041).
		1
	}

	/// Whether transmitted datagrams might get fragmented by the IP layer
	#[inline]
	pub fn may_fragment(&self) -> bool {
		self.may_fragment
	}
}

fn unsupported(e: &io::Error) -> bool {
	matches!(e.raw_os_error(), Some(WinSock::WSAENOPROTOOPT | WinSock::WSAEOPNOTSUPP))
}

fn received_from(source: &socket2::SockAddr, len: u32) -> io::Result<(SocketAddr, u32)> {
	let addr = source.as_socket().ok_or(io::ErrorKind::InvalidData)?;
	Ok((addr, if addr.port() == 0 { 0 } else { len }))
}

fn send(
	socket: &UdpSockRef<'_>,
	transmit: &Transmit<'_>,
	ecn_v4_supported: bool,
	ecn_v6_supported: bool,
) -> io::Result<()> {
	// we cannot use [`socket2::sendmsg()`] and [`socket2::MsgHdr`] as we do not have access
	// to the inner field which holds the WSAMSG
	let mut ctrl_buf = cmsg::Aligned([0; CMSG_LEN]);
	let daddr = socket2::SockAddr::from(transmit.destination);

	let mut data = WinSock::WSABUF {
		buf: transmit.contents.as_ptr() as *mut _,
		len: transmit.contents.len() as _,
	};

	let ctrl = WinSock::WSABUF {
		buf: ctrl_buf.0.as_mut_ptr(),
		len: ctrl_buf.0.len() as _,
	};

	let mut wsa_msg = WinSock::WSAMSG {
		name: daddr.as_ptr() as *mut _,
		namelen: daddr.len(),
		lpBuffers: &mut data,
		Control: ctrl,
		dwBufferCount: 1,
		dwFlags: 0,
	};

	// Add control messages (ECN and PKTINFO)
	let mut encoder = unsafe { cmsg::Encoder::new(&mut wsa_msg) };

	if let Some((ip, index)) = transmit.packet_info()? {
		// Winsock requires IP_PKTINFO for IPv4, including on a dual-stack socket.
		let ip = SocketAddr::new(ip.to_canonical(), 0);
		let ip = socket2::SockAddr::from(ip);
		match ip.family() {
			WinSock::AF_INET => {
				let src_ip = unsafe { ptr::read(ip.as_ptr() as *const WinSock::SOCKADDR_IN) };
				let pktinfo = WinSock::IN_PKTINFO {
					ipi_addr: src_ip.sin_addr,
					ipi_ifindex: index,
				};
				encoder.push(WinSock::IPPROTO_IP, WinSock::IP_PKTINFO, pktinfo);
			}
			WinSock::AF_INET6 => {
				let src_ip = unsafe { ptr::read(ip.as_ptr() as *const WinSock::SOCKADDR_IN6) };
				let pktinfo = WinSock::IN6_PKTINFO {
					ipi6_addr: src_ip.sin6_addr,
					ipi6_ifindex: index,
				};
				encoder.push(WinSock::IPPROTO_IPV6, WinSock::IPV6_PKTINFO, pktinfo);
			}
			_ => {
				return Err(io::Error::from(io::ErrorKind::InvalidInput));
			}
		}
	}

	// True for IPv4 or IPv4-Mapped IPv6
	let is_ipv4 = transmit.destination.is_ipv4()
		|| matches!(transmit.destination.ip(), IpAddr::V6(addr) if addr.to_ipv4_mapped().is_some());

	if (is_ipv4 && ecn_v4_supported) || (!is_ipv4 && ecn_v6_supported) {
		// ECN is a C integer https://learn.microsoft.com/en-us/windows/win32/winsock/winsock-ecn
		let ecn = transmit.ecn.map_or(0, |x| x as c_int);
		if is_ipv4 {
			encoder.push(WinSock::IPPROTO_IP, WinSock::IP_ECN, ecn);
		} else {
			encoder.push(WinSock::IPPROTO_IPV6, WinSock::IPV6_ECN, ecn);
		}
	}

	// Segment size is a u32 https://learn.microsoft.com/en-us/windows/win32/api/ws2tcpip/nf-ws2tcpip-wsasetudpsendmessagesize
	if let Some(segment_size) = transmit.effective_segment_size() {
		encoder.push(WinSock::IPPROTO_UDP, WinSock::UDP_SEND_MSG_SIZE, segment_size as u32);
	}

	encoder.finish();

	let mut len = 0;
	let rc = unsafe {
		WinSock::WSASendMsg(
			socket.0.as_raw_socket() as usize,
			&wsa_msg,
			0,
			&mut len,
			ptr::null_mut(),
			None,
		)
	};

	match rc {
		0 => Ok(()),
		_ => Err(io::Error::last_os_error()),
	}
}

/// Reads a socket option into a zero-initialized `T`.
///
/// # Safety
///
/// `T` must be valid for the all-zero bit pattern: Windows may fill fewer bytes than
/// `size_of::<T>()`, as it does for `IPV6_V6ONLY`.
unsafe fn get_socket_option<T>(socket: &impl AsRawSocket, level: i32, name: i32) -> io::Result<T> {
	let mut value = MaybeUninit::<T>::zeroed();
	let mut len = size_of::<T>() as i32;
	let rc = unsafe {
		WinSock::getsockopt(
			socket.as_raw_socket() as usize,
			level,
			name,
			value.as_mut_ptr() as _,
			&mut len,
		)
	};

	match rc == 0 {
		// SAFETY: `value` is zero-initialized and `getsockopt` only writes within it.
		true => Ok(unsafe { value.assume_init() }),
		false => Err(io::Error::last_os_error()),
	}
}

fn set_socket_option(socket: &impl AsRawSocket, level: i32, name: i32, value: u32) -> io::Result<()> {
	let rc = unsafe {
		WinSock::setsockopt(
			socket.as_raw_socket() as usize,
			level,
			name,
			&value as *const _ as _,
			size_of_val(&value) as _,
		)
	};

	match rc == 0 {
		true => Ok(()),
		false => Err(io::Error::last_os_error()),
	}
}

pub(crate) const BATCH_SIZE: usize = 1;
// Enough to store max(IP_PKTINFO + IP_ECN, IPV6_PKTINFO + IPV6_ECN) + max(UDP_SEND_MSG_SIZE, UDP_COALESCED_INFO) bytes (header + data) and some extra margin
const CMSG_LEN: usize = 128;
const OPTION_ON: u32 = 1;

/// Names the function type inside [`WinSock::LPFN_WSARECVMSG`] without restating its signature.
trait Inner {
	type Type;
}

impl<T> Inner for Option<T> {
	type Type = T;
}

type WsaRecvMsg = <WinSock::LPFN_WSARECVMSG as Inner>::Type;

/// Resolve `WSARecvMsg` for `socket`.
///
/// The pointer belongs to the Winsock provider serving `socket`, so it has to be resolved per
/// socket: calling one provider's `WSARecvMsg` on another provider's socket crashes when a layered
/// service provider is installed. See <https://bugzilla.mozilla.org/show_bug.cgi?id=2068899>.
fn resolve_wsa_recvmsg(socket: &impl AsRawSocket) -> WinSock::LPFN_WSARECVMSG {
	// Detect if OS expose WSARecvMsg API based on
	// https://github.com/Azure/mio-uds-windows/blob/a3c97df82018086add96d8821edb4aa85ec1b42b/src/stdnet/ext.rs#L601
	let guid = WinSock::WSAID_WSARECVMSG;
	let mut func = None;
	let mut len = 0;

	// Safety: Option handles the NULL pointer with a None value
	let rc = unsafe {
		WinSock::WSAIoctl(
			socket.as_raw_socket() as _,
			WinSock::SIO_GET_EXTENSION_FUNCTION_POINTER,
			&guid as *const _ as *const _,
			size_of_val(&guid) as u32,
			&mut func as *mut _ as *mut _,
			size_of_val(&func) as u32,
			&mut len,
			ptr::null_mut(),
			None,
		)
	};

	if rc == -1 {
		debug!(
			"ignoring WSARecvMsg function pointer due to ioctl error: {}",
			io::Error::last_os_error()
		);
		return None;
	}
	if len as usize != size_of_val(&func) {
		debug!("ignoring WSARecvMsg function pointer due to pointer size mismatch");
		return None;
	}

	func
}

fn max_gso_segments(socket: &impl AsRawSocket) -> usize {
	const GSO_SIZE: c_uint = 1500;
	match set_socket_option(socket, WinSock::IPPROTO_UDP, WinSock::UDP_SEND_MSG_SIZE, GSO_SIZE) {
		Ok(()) => {
			// Disable USO again at the socket level so that it is only enabled per message through
			// the `UDP_SEND_MSG_SIZE` control message. This mirrors the Linux behaviour, see:
			// - https://github.com/quinn-rs/quinn/issues/2818
			// - https://learn.microsoft.com/en-us/windows/win32/winsock/ipproto-udp-socket-options
			let _ = set_socket_option(socket, WinSock::IPPROTO_UDP, WinSock::UDP_SEND_MSG_SIZE, 0);

			// Empirically found on Windows 11 x64
			512
		}
		Err(_) => 1,
	}
}
