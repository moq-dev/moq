#[cfg(not(any(apple, target_os = "openbsd", solarish)))]
use std::ptr;
use std::{
	io::{self, IoSliceMut},
	mem::{self, MaybeUninit},
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
	os::fd::AsRawFd,
	sync::{
		Once,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};

use socket2::SockRef;

use super::{EcnCodepoint, RecvMeta, Transmit, UdpSockRef, cmsg};

#[cfg(any(target_os = "linux", target_os = "android"))]
use super::linux::gso;

/// Tokio-compatible UDP socket with some useful specializations
///
/// Unlike a standard tokio UDP socket, this allows ECN bits to be read and written on some
/// platforms.
#[derive(Debug)]
pub struct UdpSocketState {
	max_gso_segments: AtomicUsize,
	gro_segments: usize,
	may_fragment: bool,

	/// Whether the socket is IPv6, and so names IPv4 peers by their IPv4-mapped addresses.
	is_ipv6: bool,

	/// True once a send that `sendmsg` refused went through without its `IP_TOS` cmsg.
	///
	/// If enabled, we assume that old kernel is used and switch to fallback mode.
	/// In particular, we do not use IP_TOS cmsg_type in this case,
	/// which is not supported on Linux <3.13 and results in not sending the UDP packet at all.
	sendmsg_einval: AtomicBool,

	/// `SO_SNDBUF` once [`Self::new`] raised it to the safe minimum.
	#[cfg(apple)]
	send_buffer_size: usize,
}

impl UdpSocketState {
	/// Configures `sock` for this platform's offloads and ancillary data and returns its state.
	pub fn new(sock: UdpSockRef<'_>) -> io::Result<Self> {
		let io = sock.0;
		// `cmsg::LEN` is sized at compile time for the options enabled below.
		assert!(
			align_of::<libc::cmsghdr>() <= align_of::<cmsg::Aligned<[u8; 0]>>(),
			"control message buffers will be misaligned"
		);

		io.set_nonblocking(true)?;

		let addr = io.local_addr()?;
		let is_ipv4 = addr.family() == libc::AF_INET as libc::sa_family_t;

		// mac and ios do not support IP_RECVTOS on dual-stack sockets :(
		// older macos versions also don't have the flag and will error out if we don't ignore it
		#[cfg(not(any(
			target_os = "openbsd",
			target_os = "netbsd",
			target_os = "dragonfly",
			target_os = "hurd",
			solarish
		)))]
		if (is_ipv4 || !io.only_v6()?)
			&& let Err(_err) = set_socket_option(&*io, libc::IPPROTO_IP, libc::IP_RECVTOS, OPTION_ON)
		{
			crate::udp::log::debug!("Ignoring error setting IP_RECVTOS on socket: {_err:?}");
		}

		let mut may_fragment = false;
		#[cfg_attr(
			not(any(target_os = "linux", target_os = "android")),
			expect(unused_mut, reason = "only the Linux GRO path sets it")
		)]
		let mut gro_segments = 1;

		#[cfg(any(target_os = "linux", target_os = "android"))]
		{
			// Forbid IPv4 fragmentation. Set even for IPv6 to account for IPv6 mapped IPv4 addresses.
			// Set `may_fragment` to `true` if this option is not supported on the platform.
			may_fragment |=
				!set_socket_option_supported(&*io, libc::IPPROTO_IP, libc::IP_MTU_DISCOVER, libc::IP_PMTUDISC_PROBE)?;

			if is_ipv4 {
				set_socket_option(&*io, libc::IPPROTO_IP, libc::IP_PKTINFO, OPTION_ON)?;
			} else {
				// Set `may_fragment` to `true` if this option is not supported on the platform.
				may_fragment |= !set_socket_option_supported(
					&*io,
					libc::IPPROTO_IPV6,
					libc::IPV6_MTU_DISCOVER,
					libc::IPV6_PMTUDISC_PROBE,
				)?;
			}

			if set_socket_option(&*io, libc::SOL_UDP, libc::UDP_GRO, OPTION_ON).is_ok() {
				// As defined in net/ipv4/udp_offload.c
				// #define UDP_GRO_CNT_MAX 64
				//
				// NOTE: this MUST be set to UDP_GRO_CNT_MAX to ensure that the receive buffer size
				// (get_max_udp_payload_size() * gro_segments()) is large enough to hold the largest GRO
				// list the kernel might potentially produce. See
				// https://github.com/quinn-rs/quinn/pull/1354.
				gro_segments = 64
			}

			if let Err(_err) = set_socket_option(&*io, libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, OPTION_ON) {
				crate::udp::log::debug!("Ignoring error setting SO_TIMESTAMPNS on socket: {_err:?}");
			}
		}
		#[cfg(any(target_os = "freebsd", apple))]
		{
			if is_ipv4 {
				// Set `may_fragment` to `true` if this option is not supported on the platform.
				may_fragment |= !set_socket_option_supported(&*io, libc::IPPROTO_IP, libc::IP_DONTFRAG, OPTION_ON)?;
			}
		}
		#[cfg(any(bsd, apple, solarish))]
		// IP_RECVDSTADDR == IP_SENDSRCADDR on FreeBSD
		// macOS uses only IP_RECVDSTADDR, no IP_SENDSRCADDR on macOS (the same on Solaris)
		// macOS also supports IP_PKTINFO
		{
			if is_ipv4 {
				set_socket_option(&*io, libc::IPPROTO_IP, libc::IP_RECVDSTADDR, OPTION_ON)?;
			}
		}

		// Options standardized in RFC 3542
		#[cfg(not(target_os = "redox"))]
		if !is_ipv4 {
			set_socket_option(&*io, libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO, OPTION_ON)?;
			set_socket_option(&*io, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS, OPTION_ON)?;
			// Linux's IP_PMTUDISC_PROBE allows us to operate under interface MTU rather than the
			// kernel's path MTU guess, but actually disabling fragmentation requires this too. See
			// __ip6_append_data in ip6_output.c.
			// Set `may_fragment` to `true` if this option is not supported on the platform.
			may_fragment |= !set_socket_option_supported(&*io, libc::IPPROTO_IPV6, libc::IPV6_DONTFRAG, OPTION_ON)?;
		}

		// Enlarge SO_SNDBUF to a safe minimum.
		#[cfg(apple)]
		if io.send_buffer_size().is_ok_and(|cur| cur < Self::MIN_SAFE_SNDBUF) {
			let _ = io.set_send_buffer_size(Self::MIN_SAFE_SNDBUF);
		}

		Ok(Self {
			max_gso_segments: AtomicUsize::new(gso::max_gso_segments(&*io)),
			gro_segments,
			may_fragment,
			is_ipv6: !is_ipv4,
			sendmsg_einval: AtomicBool::new(false),
			#[cfg(apple)]
			send_buffer_size: io.send_buffer_size().unwrap_or(usize::MAX),
		})
	}

	/// Sends a [`Transmit`] on the given socket without any additional error handling
	pub fn try_send(&self, socket: UdpSockRef<'_>, transmit: &Transmit<'_>) -> io::Result<()> {
		super::validate_segment_size(transmit.segment_size)?;
		#[cfg(not(any(target_os = "linux", target_os = "android", apple)))]
		if transmit.interface_index.is_some()
			&& (is_ipv4(transmit.destination) || cfg!(any(target_os = "redox", target_os = "hurd")))
		{
			return Err(io::ErrorKind::Unsupported.into());
		}
		send(self, socket.0, transmit)
	}

	/// Receives datagrams into `bufs`, filling one [`RecvMeta`] per message, and returns how many messages arrived.
	#[cfg(not(any(
		apple,
		target_os = "openbsd",
		target_os = "netbsd",
		target_os = "dragonfly",
		target_os = "redox",
		target_os = "hurd",
		solarish
	)))]
	pub fn recv(
		&self,
		socket: UdpSockRef<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> io::Result<usize> {
		let received = recv_via_recvmmsg(socket.0, bufs, meta)?;
		self.map_senders(&mut meta[..received]);
		Ok(received)
	}

	/// Receives datagrams into `bufs`, filling one [`RecvMeta`] per message, and returns how many messages arrived.
	#[cfg(any(
		target_os = "openbsd",
		target_os = "netbsd",
		target_os = "dragonfly",
		target_os = "redox",
		target_os = "hurd",
		solarish,
		apple
	))]
	pub fn recv(
		&self,
		socket: UdpSockRef<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> io::Result<usize> {
		let received = recv_single(socket.0, bufs, meta)?;
		self.map_senders(&mut meta[..received]);
		Ok(received)
	}

	/// Rewrites IPv4 senders as IPv4-mapped on an IPv6 socket, the form it sends to them in.
	///
	/// BSD-derived kernels, macOS included, report a plain `AF_INET` sender once a dual-stack socket
	/// is bound to an IPv4-mapped address, though an unspecified bind reports a mapped one.
	fn map_senders(&self, meta: &mut [RecvMeta]) {
		if !self.is_ipv6 {
			return;
		}
		for meta in meta {
			if let SocketAddr::V4(addr) = meta.addr {
				meta.addr = SocketAddr::from((addr.ip().to_ipv6_mapped(), addr.port()));
			}
		}
	}

	/// Maximum number of segments to transmit if Generic Send Offload (GSO) is enabled
	///
	/// This is 1 if the platform doesn't support GSO.
	///
	/// Subject to change if errors are detected while using GSO.
	#[inline]
	pub fn max_gso_segments(&self) -> usize {
		self.max_gso_segments.load(Ordering::Relaxed)
	}

	/// The number of segments to read when GRO is enabled
	///
	/// Used as a factor to compute the receive buffer size.
	///
	/// Returns 1 if the platform doesn't support GRO.
	#[inline]
	pub fn gro_segments(&self) -> usize {
		self.gro_segments
	}

	/// Whether transmitted datagrams might get fragmented by the IP layer
	///
	/// Returns `false` on targets which employ e.g. the `IPV6_DONTFRAG` socket option.
	#[inline]
	pub fn may_fragment(&self) -> bool {
		self.may_fragment
	}

	/// Returns true if a refused send previously went through without its `IP_TOS` cmsg.
	pub(crate) fn sendmsg_einval(&self) -> bool {
		self.sendmsg_einval.load(Ordering::Relaxed)
	}

	/// Records that a refused send went through without its `IP_TOS` cmsg.
	#[cfg(not(any(apple, target_os = "openbsd", target_os = "netbsd")))]
	fn set_sendmsg_einval(&self) {
		self.sendmsg_einval.store(true, Ordering::Relaxed)
	}

	/// Smallest `SO_SNDBUF` that mitigates <https://feedbackassistant.apple.com/feedback/23671230>:
	/// On macOS, a non-blocking SOCK_DGRAM `sendmsg`/`sendmsg_x` call with ancillary data returns
	/// `EWOULDBLOCK` when the payload length is at or just under `SO_SNDBUF`.
	#[cfg(apple)]
	const MIN_SAFE_SNDBUF: usize = 65535 + cmsg::LEN;

	/// Safety net returning `EMSGSIZE` for payload sizes in the bug's region.
	#[cfg(apple)]
	pub(crate) fn check_send_buffer_limit(&self, resid: usize, hdr: &impl cmsg::MsgHdr) -> io::Result<()> {
		let needed = resid.saturating_add(hdr.control_len());
		let sndbuf = self.send_buffer_size;
		if needed > sndbuf {
			crate::udp::log::debug!("EMSGSIZE for {needed}-byte send: exceeds SO_SNDBUF ({sndbuf})");
			return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
		}
		Ok(())
	}
}

#[cfg(not(any(apple, target_os = "openbsd", target_os = "netbsd")))]
fn send(state: &UdpSocketState, io: SockRef<'_>, transmit: &Transmit<'_>) -> io::Result<()> {
	#[cfg_attr(not(target_os = "freebsd"), expect(unused_mut, reason = "only mutable on FreeBSD"))]
	let mut encode_src_ip = true;
	#[cfg(target_os = "freebsd")]
	{
		let addr = io.local_addr()?;
		let is_ipv4 = addr.family() == libc::AF_INET as libc::sa_family_t;
		if is_ipv4 {
			if let Some(socket) = addr.as_socket_ipv4() {
				encode_src_ip = socket.ip() == &Ipv4Addr::UNSPECIFIED;
			}
		}
	}
	let mut msg_hdr: libc::msghdr = unsafe { mem::zeroed() };
	let mut iovec: libc::iovec = unsafe { mem::zeroed() };
	let mut cmsgs = cmsg::Aligned([0u8; cmsg::LEN]);
	let dst_addr = socket2::SockAddr::from(transmit.destination);
	let mut sendmsg_einval = state.sendmsg_einval();
	let mut retried = false;
	prepare_msg(
		transmit,
		&dst_addr,
		&mut msg_hdr,
		&mut iovec,
		&mut cmsgs,
		encode_src_ip,
		sendmsg_einval,
	)?;

	loop {
		let n = unsafe { libc::sendmsg(io.as_raw_fd(), &msg_hdr, 0) };

		if n >= 0 {
			// The same datagram went through without `IP_TOS`, so that is what was refused.
			if retried {
				state.set_sendmsg_einval();
			}
			return Ok(());
		}

		let e = io::Error::last_os_error();
		match e.kind() {
			// Retry the transmission
			io::ErrorKind::Interrupted => continue,
			io::ErrorKind::WouldBlock => return Err(e),
			_ => {
				// Some network adapters and drivers do not support GSO. Unfortunately, Linux
				// offers no easy way for us to detect this short of an EIO or sometimes EINVAL
				// when we try to actually send datagrams using it.
				#[cfg(any(target_os = "linux", target_os = "android"))]
				if let Some(libc::EIO) | Some(libc::EINVAL) = e.raw_os_error()
					&& let Some(segment_size) = transmit.effective_segment_size()
				{
					// Immediately retry this batch as individual datagrams rather than waiting
					// for the upper layer to time out and retransmit. This includes GSO batches
					// built before offload was halted. The individual sends carry no
					// `UDP_SEGMENT`, so a repeated failure falls through below instead of
					// recursing.
					return send_individual_datagrams(state, io, transmit, segment_size);
				}

				// Some arguments to `sendmsg` are not supported. Retry without `IP_TOS` if this
				// send carried it.
				if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::EIO))
					&& !sendmsg_einval
					&& is_ipv4(transmit.destination)
				{
					sendmsg_einval = true;
					retried = true;
					prepare_msg(
						transmit,
						&dst_addr,
						&mut msg_hdr,
						&mut iovec,
						&mut cmsgs,
						encode_src_ip,
						sendmsg_einval,
					)?;
					continue;
				}

				return Err(e);
			}
		}
	}
}

/// Resends a refused GSO batch one datagram at a time, halting offload once one goes through.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn send_individual_datagrams(
	state: &UdpSocketState,
	io: SockRef<'_>,
	transmit: &Transmit<'_>,
	segment_size: usize,
) -> io::Result<()> {
	debug_assert!(segment_size > 0, "GSO batch with a zero segment size");

	for contents in transmit.contents.chunks(segment_size) {
		let io = SockRef::from(&*io);
		let transmit = Transmit {
			contents,
			segment_size: None,
			..*transmit
		};
		send(state, io, &transmit)?;

		// Segmentation is what was refused only if the datagrams go out alone.
		if state.max_gso_segments.swap(1, Ordering::Relaxed) > 1 {
			crate::udp::log::info!("GSO send rejected; halting segmentation offload");
		}
	}

	Ok(())
}

#[cfg(any(target_os = "openbsd", target_os = "netbsd", apple))]
fn send(state: &UdpSocketState, io: SockRef<'_>, transmit: &Transmit<'_>) -> io::Result<()> {
	send_single(state, io, transmit)
}

#[cfg(any(target_os = "openbsd", target_os = "netbsd", apple))]
pub(crate) fn send_single(state: &UdpSocketState, io: SockRef<'_>, transmit: &Transmit<'_>) -> io::Result<()> {
	let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
	let mut iov: libc::iovec = unsafe { mem::zeroed() };
	let mut ctrl = cmsg::Aligned([0u8; cmsg::LEN]);
	let addr = socket2::SockAddr::from(transmit.destination);
	prepare_msg(
		transmit,
		&addr,
		&mut hdr,
		&mut iov,
		&mut ctrl,
		cfg!(apple) || cfg!(target_os = "openbsd") || cfg!(target_os = "netbsd"),
		state.sendmsg_einval(),
	)?;
	#[cfg(apple)]
	state.check_send_buffer_limit(transmit.contents.len(), &hdr)?;
	retry_if_interrupted(|| unsafe { libc::sendmsg(io.as_raw_fd(), &hdr, 0) })?;
	Ok(())
}

/// Receive using the batched `recvmmsg` syscall
#[cfg(not(any(
	apple,
	target_os = "openbsd",
	target_os = "netbsd",
	target_os = "dragonfly",
	target_os = "redox",
	target_os = "hurd",
	solarish
)))]
fn recv_via_recvmmsg(io: SockRef<'_>, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> io::Result<usize> {
	// SAFETY: an all-zero `sockaddr_storage` is a valid value. The kernel writes only the
	// address's own length, so the rest must be initialized before it is read.
	let mut names = [unsafe { mem::zeroed::<libc::sockaddr_storage>() }; BATCH_SIZE];
	let mut ctrls = [cmsg::Aligned(MaybeUninit::<[u8; cmsg::LEN]>::uninit()); BATCH_SIZE];
	let mut hdrs = unsafe { mem::zeroed::<[libc::mmsghdr; BATCH_SIZE]>() };
	let max_msg_count = bufs.len().min(meta.len()).min(BATCH_SIZE);
	if max_msg_count == 0 {
		return Ok(0);
	}
	for i in 0..max_msg_count {
		prepare_recv(&mut bufs[i], &mut names[i], &mut ctrls[i], &mut hdrs[i].msg_hdr);
	}
	let msg_count = retry_if_interrupted(|| unsafe {
		libc::recvmmsg(
			io.as_raw_fd(),
			hdrs.as_mut_ptr(),
			max_msg_count as _,
			0,
			ptr::null_mut::<libc::timespec>(),
		) as isize
	})?;
	for i in 0..(msg_count as usize) {
		let hdr = &hdrs[i].msg_hdr;
		meta[i] = decode_recv(&names[i], hdr, hdr.msg_flags, hdrs[i].msg_len as usize)?;
	}
	Ok(msg_count as usize)
}

#[cfg(any(
	test,
	target_os = "openbsd",
	target_os = "netbsd",
	target_os = "dragonfly",
	target_os = "redox",
	target_os = "hurd",
	solarish,
	apple
))]
pub(crate) fn recv_single(io: SockRef<'_>, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> io::Result<usize> {
	if bufs.is_empty() || meta.is_empty() {
		return Ok(0);
	}
	// SAFETY: an all-zero `sockaddr_storage` is a valid value. The kernel writes only the
	// address's own length, so the rest must be initialized before it is read.
	let mut name = unsafe { mem::zeroed::<libc::sockaddr_storage>() };
	let mut ctrl = cmsg::Aligned(MaybeUninit::<[u8; cmsg::LEN]>::uninit());
	let mut hdr = unsafe { mem::zeroed::<libc::msghdr>() };
	let n = loop {
		let n = retry_if_interrupted(|| {
			prepare_recv(&mut bufs[0], &mut name, &mut ctrl, &mut hdr);
			unsafe { libc::recvmsg(io.as_raw_fd(), &mut hdr, 0) }
		})?;
		if hdr.msg_flags & libc::MSG_TRUNC == 0 {
			break n;
		}
	};
	meta[0] = decode_recv(&name, &hdr, hdr.msg_flags, n as usize)?;
	Ok(1)
}

/// True for IPv4 or IPv4-mapped IPv6, whose ECN mark travels in `IP_TOS`.
fn is_ipv4(destination: SocketAddr) -> bool {
	destination.ip().to_canonical().is_ipv4()
}

fn prepare_msg(
	transmit: &Transmit<'_>,
	dst_addr: &socket2::SockAddr,
	hdr: &mut libc::msghdr,
	iov: &mut libc::iovec,
	ctrl: &mut cmsg::Aligned<[u8; cmsg::LEN]>,
	#[cfg_attr(
		not(any(bsd, solarish)),
		expect(unused_variables, reason = "only used on BSD & Solaris")
	)]
	encode_src_ip: bool,
	sendmsg_einval: bool,
) -> io::Result<()> {
	iov.iov_base = transmit.contents.as_ptr() as *const _ as *mut _;
	iov.iov_len = transmit.contents.len();

	// SAFETY: Casting the pointer to a mutable one is legal,
	// as sendmsg is guaranteed to not alter the mutable pointer
	// as per the POSIX spec. See the section on the sys/socket.h
	// header for details. The type is only mutable in the first
	// place because it is reused by recvmsg as well.
	let name = dst_addr.as_ptr() as *mut libc::c_void;
	let namelen = dst_addr.len();
	hdr.msg_name = name as *mut _;
	hdr.msg_namelen = namelen;
	hdr.msg_iov = iov;
	hdr.msg_iovlen = 1;

	hdr.msg_control = ctrl.0.as_mut_ptr() as _;
	hdr.msg_controllen = cmsg::LEN as _;
	let mut encoder = unsafe { cmsg::Encoder::new(hdr) };
	let ecn = transmit.ecn.map_or(0, |x| x as libc::c_int);
	if is_ipv4(transmit.destination) {
		if !sendmsg_einval {
			#[cfg(not(target_os = "netbsd"))]
			{
				encoder.push(libc::IPPROTO_IP, libc::IP_TOS, ecn as IpTosTy);
			}
		}
	} else {
		#[cfg(not(target_os = "redox"))]
		encoder.push(libc::IPPROTO_IPV6, libc::IPV6_TCLASS, ecn);
	}

	if let Some(segment_size) = transmit.effective_segment_size() {
		gso::set_segment_size(&mut encoder, segment_size as u16);
	}

	if let Some((ip, index)) = transmit.packet_info()? {
		match ip {
			IpAddr::V4(v4) => {
				#[cfg(any(target_os = "linux", target_os = "android", apple))]
				{
					let pktinfo = libc::in_pktinfo {
						ipi_ifindex: index as _,
						ipi_spec_dst: libc::in_addr {
							s_addr: u32::from_ne_bytes(v4.octets()),
						},
						ipi_addr: libc::in_addr { s_addr: 0 },
					};
					encoder.push(libc::IPPROTO_IP, libc::IP_PKTINFO, pktinfo);
				}
				#[cfg(any(bsd, solarish))]
				{
					if encode_src_ip {
						let addr = libc::in_addr {
							s_addr: u32::from_ne_bytes(v4.octets()),
						};
						encoder.push(libc::IPPROTO_IP, libc::IP_RECVDSTADDR, addr);
					}
				}
			}
			#[cfg(any(target_os = "redox", target_os = "hurd"))]
			IpAddr::V6(_) => {}
			#[cfg(not(any(target_os = "redox", target_os = "hurd")))]
			IpAddr::V6(v6) => {
				let pktinfo = libc::in6_pktinfo {
					ipi6_ifindex: index as _,
					ipi6_addr: libc::in6_addr { s6_addr: v6.octets() },
				};
				encoder.push(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, pktinfo);
			}
		}
	}

	encoder.finish();
	Ok(())
}

fn prepare_recv(
	buf: &mut IoSliceMut<'_>,
	name: &mut libc::sockaddr_storage,
	ctrl: &mut cmsg::Aligned<MaybeUninit<[u8; cmsg::LEN]>>,
	hdr: &mut libc::msghdr,
) {
	hdr.msg_name = (name as *mut libc::sockaddr_storage).cast();
	hdr.msg_namelen = size_of::<libc::sockaddr_storage>() as _;
	hdr.msg_iov = buf as *mut IoSliceMut<'_> as *mut libc::iovec;
	hdr.msg_iovlen = 1;
	hdr.msg_control = ctrl.0.as_mut_ptr() as _;
	hdr.msg_controllen = cmsg::LEN as _;
	hdr.msg_flags = 0;
}

/// Decodes a received datagram's address and control messages
///
/// `flags` are the `msg_flags` the kernel returned. `MSG_CTRUNC` keeps the datagram with the
/// metadata that fit: losing metadata beats losing the packet.
///
/// A datagram from source port 0 is dropped, since no reply can reach it. It decodes as empty so
/// the rest of the batch keeps its place in the caller's buffers.
pub(crate) fn decode_recv<M: cmsg::MsgHdr<ControlMessage = libc::cmsghdr>>(
	name: &libc::sockaddr_storage,
	hdr: &M,
	flags: libc::c_int,
	len: usize,
) -> io::Result<RecvMeta> {
	if flags & libc::MSG_CTRUNC != 0 {
		static CTRUNC: Once = Once::new();
		CTRUNC.call_once(|| {
			crate::udp::log::warn!(
				"control messages truncated to {} bytes; some receive metadata is lost",
				cmsg::LEN
			);
		});
	}
	let addr = decode_socket_addr(name)?;
	let len = if addr.port() == 0 { 0 } else { len };
	let mut ctrl = ControlMetadata {
		ecn_bits: 0,
		dst_ip: None,
		interface_index: None,
		stride: len,
		timestamp: None,
	};

	let cmsg_iter = unsafe { cmsg::Iter::new(hdr) };
	for cmsg in cmsg_iter {
		ctrl.decode(cmsg);
	}

	Ok(RecvMeta {
		len,
		stride: ctrl.stride,
		addr,
		ecn: EcnCodepoint::from_bits(ctrl.ecn_bits),
		dst_ip: ctrl.dst_ip,
		interface_index: ctrl.interface_index,
		timestamp: ctrl.timestamp,
	})
}

/// Metadata decoded from control messages
struct ControlMetadata {
	ecn_bits: u8,
	dst_ip: Option<IpAddr>,
	interface_index: Option<u32>,
	stride: usize,
	timestamp: Option<Duration>,
}

impl ControlMetadata {
	/// Decodes a control message and updates the metadata state
	///
	/// A message too short for its type is skipped.
	fn decode(&mut self, cmsg: cmsg::CMsg<'_, libc::cmsghdr>) {
		// SAFETY: each payload type below is plain data, valid for any bytes.
		match (cmsg.cmsg_level, cmsg.cmsg_type) {
			(libc::IPPROTO_IP, libc::IP_TOS) => {
				if let Some(bits) = unsafe { cmsg.decode::<u8>() } {
					self.ecn_bits = bits;
				}
			}
			// FreeBSD uses IP_RECVTOS here, and we can be liberal because cmsgs are opt-in.
			#[cfg(not(any(
				target_os = "openbsd",
				target_os = "netbsd",
				target_os = "dragonfly",
				target_os = "hurd",
				solarish
			)))]
			(libc::IPPROTO_IP, libc::IP_RECVTOS) => {
				if let Some(bits) = unsafe { cmsg.decode::<u8>() } {
					self.ecn_bits = bits;
				}
			}
			#[cfg(not(target_os = "redox",))]
			(libc::IPPROTO_IPV6, libc::IPV6_TCLASS) => {
				// Temporary hack around broken macos ABI. Remove once upstream fixes it.
				// https://bugreport.apple.com/web/?problemID=48761855
				#[cfg(apple)]
				let bits = {
					use cmsg::CMsgHdr as _;
					if cmsg.len() == libc::cmsghdr::cmsg_len(size_of::<u8>()) {
						unsafe { cmsg.decode::<u8>() }
					} else {
						unsafe { cmsg.decode::<libc::c_int>() }.map(|tclass| tclass as u8)
					}
				};
				#[cfg(not(apple))]
				let bits = unsafe { cmsg.decode::<libc::c_int>() }.map(|tclass| tclass as u8);
				if let Some(bits) = bits {
					self.ecn_bits = bits;
				}
			}
			#[cfg(any(target_os = "linux", target_os = "android"))]
			(libc::IPPROTO_IP, libc::IP_PKTINFO) => {
				if let Some(pktinfo) = unsafe { cmsg.decode::<libc::in_pktinfo>() } {
					self.dst_ip = Some(IpAddr::V4(Ipv4Addr::from(pktinfo.ipi_addr.s_addr.to_ne_bytes())));
					self.interface_index = Some(pktinfo.ipi_ifindex as u32);
				}
			}
			#[cfg(any(bsd, apple))]
			(libc::IPPROTO_IP, libc::IP_RECVDSTADDR) => {
				if let Some(in_addr) = unsafe { cmsg.decode::<libc::in_addr>() } {
					self.dst_ip = Some(IpAddr::V4(Ipv4Addr::from(in_addr.s_addr.to_ne_bytes())));
				}
			}
			#[cfg(not(any(target_os = "redox", target_os = "hurd")))]
			(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) => {
				if let Some(pktinfo) = unsafe { cmsg.decode::<libc::in6_pktinfo>() } {
					self.dst_ip = Some(IpAddr::V6(Ipv6Addr::from(pktinfo.ipi6_addr.s6_addr)));
					#[cfg_attr(
						not(target_os = "android"),
						expect(clippy::unnecessary_cast, reason = "`ipi6_ifindex` is already `u32` off Android")
					)]
					{
						self.interface_index = Some(pktinfo.ipi6_ifindex as u32);
					}
				}
			}
			#[cfg(any(target_os = "linux", target_os = "android"))]
			(libc::SOL_UDP, libc::UDP_GRO) => {
				// A zero stride would split the payload into empty datagrams forever, so it keeps the
				// datagram's own length, as a negative one does.
				if let Some(stride) =
					unsafe { cmsg.decode::<libc::c_int>() }.and_then(|stride| usize::try_from(stride).ok())
					&& stride > 0
				{
					self.stride = stride;
				}
			}
			#[cfg(any(target_os = "linux", target_os = "android"))]
			(libc::SOL_SOCKET, libc::SCM_TIMESTAMPNS) => {
				if let Some(ts) = unsafe { cmsg.decode::<libc::timespec>() } {
					let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
					let nsecs = u32::try_from(ts.tv_nsec).unwrap_or(0);
					self.timestamp = Some(Duration::new(secs, nsecs));
				}
			}
			_ => {}
		}
	}
}

/// Decodes a `sockaddr_storage` into a `SocketAddr`
pub(crate) fn decode_socket_addr(name: &libc::sockaddr_storage) -> io::Result<SocketAddr> {
	match libc::c_int::from(name.ss_family) {
		libc::AF_INET => {
			// Safety: if the ss_family field is AF_INET then storage must be a sockaddr_in.
			let addr: &libc::sockaddr_in = unsafe { &*(name as *const _ as *const libc::sockaddr_in) };
			Ok(SocketAddr::V4(SocketAddrV4::new(
				Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()),
				u16::from_be(addr.sin_port),
			)))
		}
		libc::AF_INET6 => {
			// Safety: if the ss_family field is AF_INET6 then storage must be a sockaddr_in6.
			let addr: &libc::sockaddr_in6 = unsafe { &*(name as *const _ as *const libc::sockaddr_in6) };
			Ok(SocketAddr::V6(SocketAddrV6::new(
				Ipv6Addr::from(addr.sin6_addr.s6_addr),
				u16::from_be(addr.sin6_port),
				addr.sin6_flowinfo,
				addr.sin6_scope_id,
			)))
		}
		f => Err(io::Error::other(format!("expected AF_INET or AF_INET6, got {f}"))),
	}
}

#[cfg(not(apple))]
// Chosen somewhat arbitrarily; might benefit from additional tuning.
pub(crate) const BATCH_SIZE: usize = 32;

#[cfg(apple)]
pub(crate) const BATCH_SIZE: usize = 1;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod gso {
	use super::*;

	pub(super) fn max_gso_segments(_socket: &impl AsRawFd) -> usize {
		1
	}

	pub(super) fn set_segment_size(_encoder: &mut cmsg::Encoder<'_, libc::msghdr>, _segment_size: u16) {}
}

#[cfg(target_os = "freebsd")]
type IpTosTy = libc::c_uchar;
#[cfg(not(any(target_os = "freebsd", target_os = "netbsd")))]
pub(crate) type IpTosTy = libc::c_int;

/// Returns whether the given socket option is supported on the current platform
///
/// Yields `Ok(true)` if the option was set successfully, `Ok(false)` if setting
/// the option raised an `ENOPROTOOPT` or `EOPNOTSUPP` error, and `Err` for any other error.
fn set_socket_option_supported(
	socket: &impl AsRawFd,
	level: libc::c_int,
	name: libc::c_int,
	value: libc::c_int,
) -> io::Result<bool> {
	match set_socket_option(socket, level, name, value) {
		Ok(()) => Ok(true),
		Err(err) if err.raw_os_error() == Some(libc::ENOPROTOOPT) => Ok(false),
		Err(err) if err.raw_os_error() == Some(libc::EOPNOTSUPP) => Ok(false),
		Err(err) => Err(err),
	}
}

pub(crate) fn set_socket_option(
	socket: &impl AsRawFd,
	level: libc::c_int,
	name: libc::c_int,
	value: libc::c_int,
) -> io::Result<()> {
	let rc = unsafe {
		libc::setsockopt(
			socket.as_raw_fd(),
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

const OPTION_ON: libc::c_int = 1;

/// Calls `f` in a loop, retrying on `EINTR`
///
/// Returns the non-negative result or the first non-`EINTR` error.
pub(crate) fn retry_if_interrupted(mut f: impl FnMut() -> isize) -> io::Result<isize> {
	loop {
		let n = f();
		if n >= 0 {
			return Ok(n);
		}
		let e = io::Error::last_os_error();
		if e.kind() != io::ErrorKind::Interrupted {
			return Err(e);
		}
	}
}

#[cfg(test)]
mod tests {
	#[test]
	fn empty_receive_slices_return_zero() {
		let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
		assert_eq!(recv_single(SockRef::from(&socket), &mut [], &mut []).unwrap(), 0);
	}
	use super::*;
	use std::{net::UdpSocket, sync::mpsc, thread};

	#[test]
	fn recv_single_after_truncation_returns_would_block_instead_of_spin() {
		let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		receiver.set_nonblocking(true).unwrap();
		let address = receiver.local_addr().unwrap();
		let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		sender.send_to(&[0; 16], address).unwrap();

		let (done_tx, done_rx) = mpsc::channel();
		let worker = thread::spawn(move || {
			let mut buffer = [0; 8];
			let result = recv_single(
				SockRef::from(&receiver),
				&mut [IoSliceMut::new(&mut buffer)],
				&mut [RecvMeta::default()],
			);
			done_tx.send(result).unwrap();
		});
		let result = done_rx.recv_timeout(Duration::from_secs(1));
		if result.is_err() {
			// Release a regressed receive loop before failing the test.
			sender.send_to(b"ok", address).unwrap();
			done_rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
		}
		worker.join().unwrap();
		assert!(matches!(result, Ok(Err(error)) if error.kind() == io::ErrorKind::WouldBlock));
	}

	/// A coalesced ECT(0) GSO train brings every receive message at once, the GRO one included,
	/// and they all fit `cmsg::LEN` over both `recvmsg` and `recvmmsg`.
	#[test]
	#[cfg(any(target_os = "linux", target_os = "android"))]
	fn gro_train_keeps_every_cmsg() {
		const SEGMENT: usize = 128;
		const SEGMENTS: usize = 4;
		let loopback = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
		assert_ne!(loopback, 0, "no loopback interface");

		for ip in [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
			for batch in [false, true] {
				let receiver = match UdpSocket::bind((ip, 0)) {
					Err(err) if ip.is_ipv6() && err.kind() == io::ErrorKind::AddrNotAvailable => continue,
					receiver => receiver.unwrap(),
				};
				let sender = UdpSocket::bind((ip, 0)).unwrap();
				let send_state = UdpSocketState::new((&sender).into()).unwrap();
				let recv_state = UdpSocketState::new((&receiver).into()).unwrap();
				assert!(send_state.max_gso_segments() >= SEGMENTS, "no GSO");
				assert!(recv_state.gro_segments() > 1, "no GRO");
				// Block instead of polling, since loopback delivery can be asynchronous.
				receiver.set_nonblocking(false).unwrap();
				receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

				let contents = [0xab; SEGMENT * SEGMENTS];
				send_state
					.try_send(
						(&sender).into(),
						&Transmit {
							destination: receiver.local_addr().unwrap(),
							ecn: Some(EcnCodepoint::Ect0),
							contents: &contents,
							segment_size: Some(SEGMENT),
							src_ip: None,
							interface_index: Some(loopback),
						},
					)
					.unwrap();

				let mut buf = [0u8; SEGMENT * SEGMENTS];
				let mut iov = IoSliceMut::new(&mut buf);
				// SAFETY: an all-zero `sockaddr_storage` is a valid value.
				let mut name = unsafe { mem::zeroed::<libc::sockaddr_storage>() };
				let mut ctrl = cmsg::Aligned(MaybeUninit::<[u8; cmsg::LEN]>::uninit());
				let mut msg = unsafe { mem::zeroed::<libc::mmsghdr>() };
				prepare_recv(&mut iov, &mut name, &mut ctrl, &mut msg.msg_hdr);
				let fd = receiver.as_raw_fd();
				let len = if batch {
					let n = retry_if_interrupted(|| unsafe {
						libc::recvmmsg(fd, &mut msg, 1, 0, ptr::null_mut()) as isize
					})
					.unwrap();
					assert_eq!(n, 1);
					msg.msg_len as usize
				} else {
					retry_if_interrupted(|| unsafe { libc::recvmsg(fd, &mut msg.msg_hdr, 0) }).unwrap() as usize
				};

				let hdr = &msg.msg_hdr;
				let case = format!("{ip}, batch {batch}");
				assert_eq!(hdr.msg_flags & libc::MSG_CTRUNC, 0, "{case}");
				let meta = decode_recv(&name, hdr, hdr.msg_flags, len).unwrap();
				assert_eq!(meta.len, contents.len(), "{case}");
				assert_eq!(meta.stride, SEGMENT, "{case}");
				assert_eq!(meta.ecn, Some(EcnCodepoint::Ect0), "{case}");
				assert!(meta.timestamp.is_some(), "{case}");
				assert_eq!(meta.dst_ip, Some(ip), "{case}");
				assert_eq!(meta.interface_index, Some(loopback), "{case}");
			}
		}
	}

	/// A datagram from source port 0 carries nothing to the caller, since no reply can reach it.
	#[test]
	fn source_port_zero_is_dropped() {
		let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		sender.send_to(b"hello", receiver.local_addr().unwrap()).unwrap();

		let mut buf = [0u8; 16];
		let mut iov = IoSliceMut::new(&mut buf);
		// SAFETY: an all-zero `sockaddr_storage` is a valid value.
		let mut name = unsafe { mem::zeroed::<libc::sockaddr_storage>() };
		let mut ctrl = cmsg::Aligned(MaybeUninit::<[u8; cmsg::LEN]>::uninit());
		// SAFETY: all-zero is a valid `msghdr`.
		let mut hdr = unsafe { mem::zeroed::<libc::msghdr>() };
		prepare_recv(&mut iov, &mut name, &mut ctrl, &mut hdr);
		// SAFETY: `prepare_recv` pointed `hdr` at buffers that outlive the call.
		let len = retry_if_interrupted(|| unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut hdr, 0) }).unwrap();
		assert_eq!(decode_recv(&name, &hdr, hdr.msg_flags, len as usize).unwrap().len, 5);

		// Binding cannot choose port 0, so rewrite the address the kernel reported.
		// SAFETY: the kernel wrote a `sockaddr_in` for this IPv4 socket.
		unsafe { (*(&raw mut name).cast::<libc::sockaddr_in>()).sin_port = 0 };
		let meta = decode_recv(&name, &hdr, hdr.msg_flags, len as usize).unwrap();
		assert_eq!((meta.len, meta.stride), (0, 0));
	}

	#[test]
	fn recv_single_skips_truncated_datagrams() {
		let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		// Block instead of polling, since loopback delivery can be asynchronous (on FreeBSD)
		receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		let address = receiver.local_addr().unwrap();
		sender.send_to(&[0; 16], address).unwrap();
		sender.send_to(b"ok", address).unwrap();

		let mut buffer = [0; 8];
		let mut meta = [RecvMeta::default()];
		assert_eq!(
			recv_single(SockRef::from(&receiver), &mut [IoSliceMut::new(&mut buffer)], &mut meta,).unwrap(),
			1
		);
		assert_eq!(&buffer[..meta[0].len], b"ok");
		assert_eq!(meta[0].addr, sender.local_addr().unwrap());
	}
}
