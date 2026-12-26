#[cfg(apple)]
use std::io::{self, IoSlice};
#[cfg(apple)]
use std::os::fd::AsRawFd;
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::time::Duration;
use std::{
	io::IoSliceMut,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
	slice,
};

use kuic_sock::udp::{EcnCodepoint, RecvMeta, Transmit, UdpSockRef, UdpSocketState};
#[cfg(apple)]
use socket2::MsgHdr;
use socket2::Socket;

/// A sender and a receiver on loopback, IPv6 where the host has it.
fn loopback() -> (UdpSocket, UdpSocket) {
	let bind = || {
		UdpSocket::bind((Ipv6Addr::LOCALHOST, 0))
			.or_else(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)))
			.unwrap()
	};
	(bind(), bind())
}

/// `contents` to `destination` as one datagram, with nothing else asked for.
fn plain(destination: SocketAddr, contents: &[u8]) -> Transmit<'_> {
	Transmit {
		destination,
		ecn: None,
		contents,
		segment_size: None,
		src_ip: None,
	}
}

#[test]
fn a_datagram_arrives_whole() {
	// Larger than the 1500 byte segment size of the GSO probe, which must not leave segmentation
	// enabled on the socket.
	let large = vec![0xCD; 2048];
	let (send, recv) = loopback();
	let (src_ip, dst) = (send.local_addr().unwrap().ip(), recv.local_addr().unwrap());
	let (send, recv) = (send.into(), recv.into());
	test_send_recv(&send, &recv, plain(dst, b"hello"));
	test_send_recv(&send, &recv, plain(dst, &large));
	test_send_recv(
		&send,
		&recv,
		Transmit {
			src_ip: Some(src_ip),
			..plain(dst, b"hello")
		},
	);
}

#[test]
fn state_before_bind() {
	for domain in [socket2::Domain::IPV6, socket2::Domain::IPV4] {
		let Ok(socket) = Socket::new(domain, socket2::Type::DGRAM, None) else {
			continue;
		};
		UdpSocketState::new((&socket).into()).unwrap();
	}
}

#[test]
#[cfg(apple)]
fn ipv4_source_address_override() {
	use nix::{ifaddrs::getifaddrs, net::if_::InterfaceFlags};

	// A wildcard socket sending to loopback would pick 127.0.0.1, so any other assigned address
	// proves the override was honored.
	let Some(src_ip) = getifaddrs()
		.unwrap()
		.filter(|interface| interface.flags.contains(InterfaceFlags::IFF_UP))
		.filter_map(|interface| Some(interface.address?.as_sockaddr_in()?.ip()))
		.find(|ip| *ip != Ipv4Addr::LOCALHOST && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
	else {
		eprintln!("skipping source override test: no alternate assigned IPv4 address");
		return;
	};

	let send = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
	let recv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	recv.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
	let send_state = UdpSocketState::new((&send).into()).unwrap();
	UdpSockRef::from(&send).set_nonblocking(false).unwrap();

	let contents = b"hello";
	send_state
		.try_send(
			(&send).into(),
			&Transmit {
				destination: recv.local_addr().unwrap(),
				ecn: None,
				contents,
				segment_size: None,
				src_ip: Some(src_ip.into()),
			},
		)
		.unwrap();

	let mut buf = [0; 32];
	let (received, source) = recv.recv_from(&mut buf).unwrap();
	assert_eq!(&buf[..received], contents);
	assert_eq!(source.ip(), src_ip);
}

/// ECN crosses every pairing of address families, dual-stack and IPv4-mapped included.
#[test]
fn ecn_crosses_every_address_family() {
	let v6 = || Socket::from(UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap());
	#[cfg_attr(
		any(target_os = "openbsd", target_os = "netbsd", solarish),
		expect(unused_mut, reason = "these have no IPv4 ECN or dual-stack sockets")
	)]
	let mut pairs = vec![(v6(), v6(), IpAddr::from(Ipv6Addr::LOCALHOST))];
	#[cfg(not(any(target_os = "openbsd", target_os = "netbsd", solarish)))]
	{
		let v4 = || Socket::from(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
		// Dual-stack needs the unspecified address rather than a local one.
		let dual = || {
			let (domain, protocol) = (socket2::Domain::IPV6, socket2::Protocol::UDP);
			let socket = Socket::new(domain, socket2::Type::DGRAM, Some(protocol)).unwrap();
			socket.set_only_v6(false).unwrap();
			let any = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0));
			socket.bind(&any.into()).unwrap();
			socket
		};
		pairs.push((v4(), v4(), Ipv4Addr::LOCALHOST.into()));
		pairs.push((v6(), dual(), Ipv6Addr::LOCALHOST.into()));
		pairs.push((v4(), dual(), Ipv4Addr::LOCALHOST.into()));
		pairs.push((dual(), v4(), Ipv4Addr::LOCALHOST.to_ipv6_mapped().into()));
	}
	for (send, recv, ip) in &pairs {
		let port = recv.local_addr().unwrap().as_socket().unwrap().port();
		for codepoint in [EcnCodepoint::Ect0, EcnCodepoint::Ect1] {
			let transmit = Transmit {
				ecn: Some(codepoint),
				..plain(SocketAddr::new(*ip, port), b"hello")
			};
			test_send_recv(send, recv, transmit);
		}
	}
}

/// A dual-stack socket reports an IPv4 sender as IPv4-mapped wherever it is bound, and the metadata
/// it reports is enough to answer from the address the datagram reached.
#[test]
#[cfg(not(any(target_os = "openbsd", target_os = "netbsd", solarish)))]
fn a_dual_stack_socket_reports_ipv4_senders_as_mapped() {
	let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
	for bind in [Ipv6Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(), mapped] {
		let (domain, protocol) = (socket2::Domain::IPV6, socket2::Protocol::UDP);
		let dual = Socket::new(domain, socket2::Type::DGRAM, Some(protocol)).unwrap();
		dual.set_only_v6(false).unwrap();
		// Before the bind, which is what narrows some systems' sockets to IPv4.
		let state = UdpSocketState::new((&dual).into()).unwrap();
		dual.bind(&SocketAddr::from((bind, 0)).into()).unwrap();
		dual.set_nonblocking(false).unwrap();
		dual.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
		let port = dual.local_addr().unwrap().as_socket().unwrap().port();

		let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		peer.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
		let ping = Transmit {
			ecn: Some(EcnCodepoint::Ect0),
			..plain((Ipv4Addr::LOCALHOST, port).into(), b"ping")
		};
		let peer_state = UdpSocketState::new((&peer).into()).unwrap();
		peer.set_nonblocking(false).unwrap();
		peer_state.try_send((&peer).into(), &ping).unwrap();

		let mut buf = [0; 32];
		let mut meta = RecvMeta::default();
		let received = state.recv(
			(&dual).into(),
			&mut [IoSliceMut::new(&mut buf)],
			slice::from_mut(&mut meta),
		);
		assert_eq!(received.unwrap(), 1, "{bind}");
		assert_eq!(&buf[..meta.len], b"ping", "{bind}");
		assert_eq!(meta.ecn, ping.ecn, "{bind}");
		let expected = SocketAddr::from((mapped, peer.local_addr().unwrap().port()));
		assert_eq!(meta.addr, expected, "{bind}");
		assert!(meta.dst_ip.is_none_or(|ip| ip == mapped), "{bind}: {:?}", meta.dst_ip);

		let reply = Transmit {
			src_ip: meta.dst_ip,
			..plain(meta.addr, b"pong")
		};
		state.try_send((&dual).into(), &reply).unwrap();
		let (len, from) = peer.recv_from(&mut buf).unwrap();
		assert_eq!(&buf[..len], b"pong", "{bind}");
		assert_eq!(from, SocketAddr::from((Ipv4Addr::LOCALHOST, port)), "{bind}");
	}
}

const SEGMENT_SIZE: usize = 128;

#[test]
#[cfg_attr(not(any(target_os = "linux", target_os = "windows", target_os = "android")), ignore)]
fn gso() {
	let (send, recv) = loopback();
	let max_segments = UdpSocketState::new((&send).into()).unwrap().max_gso_segments();
	let msg = vec![0xAB; SEGMENT_SIZE * max_segments];
	let transmit = Transmit {
		segment_size: Some(SEGMENT_SIZE),
		..plain(recv.local_addr().unwrap(), &msg)
	};
	test_send_recv(&send.into(), &recv.into(), transmit);
}

/// A GSO batch the kernel rejects is resent as individual datagrams instead of dropped, and so is
/// one built before that rejection halted offload, as another connection on the endpoint may have:
/// it must not fall through to the `IP_TOS` fallback.
///
/// `SO_NO_CHECK` makes Linux refuse every `UDP_SEGMENT` send with `EINVAL` while plain
/// sends still go through, standing in for a driver without segmentation offload.
#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn a_rejected_gso_batch_is_resent() {
	let send = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let recv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let one: libc::c_int = 1;
	// SAFETY: `one` outlives the call, and the length passed is its size.
	let rc = unsafe {
		libc::setsockopt(
			std::os::fd::AsRawFd::as_raw_fd(&send),
			libc::SOL_SOCKET,
			libc::SO_NO_CHECK,
			(&raw const one).cast(),
			size_of_val(&one) as libc::socklen_t,
		)
	};
	assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
	let state = UdpSocketState::new((&send).into()).unwrap();
	assert!(
		state.max_gso_segments() > 1,
		"GSO unsupported, so there is no batch to reject"
	);
	UdpSockRef::from(&send).set_nonblocking(false).unwrap();
	recv.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

	let msg: Vec<u8> = (0..2 * SEGMENT_SIZE).map(|i| i as u8).collect();
	let transmit = Transmit {
		segment_size: Some(SEGMENT_SIZE),
		..plain(recv.local_addr().unwrap(), &msg)
	};
	let mut buf = [0; SEGMENT_SIZE * 2];
	for _ in 0..2 {
		state.try_send((&send).into(), &transmit).unwrap();
		assert_eq!(state.max_gso_segments(), 1);
		for segment in msg.chunks(SEGMENT_SIZE) {
			assert_eq!(recv.recv(&mut buf).unwrap(), SEGMENT_SIZE);
			assert_eq!(&buf[..SEGMENT_SIZE], segment);
		}
	}
}

/// A send that fails with and without the offloads leaves both on for the socket's other sends.
///
/// A source address the host cannot send from is refused with `EINVAL` either way, so neither GSO
/// nor ECN is at fault.
#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn unrelated_failure_keeps_offloads() {
	let msg = [0xEF; SEGMENT_SIZE * 2];
	let refused: [(IpAddr, IpAddr); 2] = [
		(Ipv4Addr::LOCALHOST.into(), Ipv4Addr::BROADCAST.into()),
		(
			Ipv6Addr::LOCALHOST.into(),
			Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
		),
	];

	for (ip, src_ip) in refused {
		let send = match UdpSocket::bind((ip, 0)) {
			Err(err) if ip.is_ipv6() && err.kind() == std::io::ErrorKind::AddrNotAvailable => continue,
			send => send.unwrap(),
		};
		let recv = UdpSocket::bind((ip, 0)).unwrap();
		let recv_state = UdpSocketState::new((&recv).into()).unwrap();
		UdpSockRef::from(&recv).set_nonblocking(false).unwrap();
		recv.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

		for segment_size in [None, Some(SEGMENT_SIZE)] {
			let case = format!("{ip}, segment {segment_size:?}");
			let state = UdpSocketState::new((&send).into()).unwrap();
			let max_segments = state.max_gso_segments();
			assert!(max_segments > 1, "GSO unsupported, so there is nothing to keep");

			let mut transmit = Transmit {
				destination: recv.local_addr().unwrap(),
				ecn: Some(EcnCodepoint::Ect0),
				contents: &msg,
				segment_size,
				src_ip: Some(src_ip),
			};
			let err = state.try_send((&send).into(), &transmit).unwrap_err();
			assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "{case}");
			assert_eq!(state.max_gso_segments(), max_segments, "{case}");

			transmit.src_ip = None;
			transmit.segment_size = None;
			state.try_send((&send).into(), &transmit).unwrap();
			let mut buf = [0; SEGMENT_SIZE * 2];
			let mut meta = RecvMeta::default();
			recv_state
				.recv(
					(&recv).into(),
					&mut [IoSliceMut::new(&mut buf)],
					slice::from_mut(&mut meta),
				)
				.unwrap();
			assert_eq!(meta.ecn, Some(EcnCodepoint::Ect0), "{case}");
		}
	}
}

/// A send that fails with and without the offloads leaves both on for the socket's other sends.
///
/// A source address the host cannot send from is refused with `EINVAL` either way, so neither GSO
/// nor ECN is at fault.
#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn unrelated_failure_keeps_offloads() {
	const SEGMENT_SIZE: usize = 128;
	let msg = [0xEF; SEGMENT_SIZE * 2];
	let refused: [(IpAddr, IpAddr); 2] = [
		(Ipv4Addr::LOCALHOST.into(), Ipv4Addr::BROADCAST.into()),
		(
			Ipv6Addr::LOCALHOST.into(),
			Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
		),
	];

	for (ip, src_ip) in refused {
		let send = match UdpSocket::bind((ip, 0)) {
			Err(err) if ip.is_ipv6() && err.kind() == std::io::ErrorKind::AddrNotAvailable => continue,
			send => send.unwrap(),
		};
		let recv = UdpSocket::bind((ip, 0)).unwrap();
		let recv_state = UdpSocketState::new((&recv).into()).unwrap();
		UdpSockRef::from(&recv).set_nonblocking(false).unwrap();
		recv.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

		for segment_size in [None, Some(SEGMENT_SIZE)] {
			let case = format!("{ip}, segment {segment_size:?}");
			let state = UdpSocketState::new((&send).into()).unwrap();
			let max_segments = state.max_gso_segments();
			assert!(max_segments > 1, "GSO unsupported, so there is nothing to keep");

			let mut transmit = Transmit {
				destination: recv.local_addr().unwrap(),
				ecn: Some(EcnCodepoint::Ect0),
				contents: &msg,
				segment_size,
				src_ip: Some(src_ip),
			};
			let err = state.try_send((&send).into(), &transmit).unwrap_err();
			assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "{case}");
			assert_eq!(state.max_gso_segments(), max_segments, "{case}");

			transmit.src_ip = None;
			transmit.segment_size = None;
			state.try_send((&send).into(), &transmit).unwrap();
			let mut buf = [0; SEGMENT_SIZE * 2];
			let mut meta = RecvMeta::default();
			recv_state
				.recv(
					(&recv).into(),
					&mut [IoSliceMut::new(&mut buf)],
					slice::from_mut(&mut meta),
				)
				.unwrap();
			assert_eq!(meta.ecn, Some(EcnCodepoint::Ect0), "{case}");
		}
	}
}

fn test_send_recv(send: &Socket, recv: &Socket, transmit: Transmit<'_>) {
	let send_state = UdpSocketState::new(send.into()).unwrap();
	let recv_state = UdpSocketState::new(recv.into()).unwrap();

	// Reverse non-blocking flag set by `UdpSocketState` to make the test non-racy
	UdpSockRef::from(send).set_nonblocking(false).unwrap();
	UdpSockRef::from(recv).set_nonblocking(false).unwrap();

	send_state.try_send(send.into(), &transmit).unwrap();

	let mut buf = [0; u16::MAX as usize];
	let mut meta = RecvMeta::default();
	let segment_size = transmit.segment_size.unwrap_or(transmit.contents.len());
	let expected_datagrams = transmit.contents.len() / segment_size;
	let mut datagrams = 0;
	while datagrams < expected_datagrams {
		let n = recv_state
			.recv(
				recv.into(),
				&mut [IoSliceMut::new(&mut buf)],
				slice::from_mut(&mut meta),
			)
			.unwrap();
		assert_eq!(n, 1);
		let segments = meta.len / meta.stride;
		for i in 0..segments {
			assert_eq!(
				&buf[(i * meta.stride)..((i + 1) * meta.stride)],
				&transmit.contents[(datagrams + i) * segment_size..(datagrams + i + 1) * segment_size]
			);
		}
		datagrams += segments;

		assert_eq!(meta.addr.port(), send.local_addr().unwrap().as_socket().unwrap().port());
		let send_v6 = send.local_addr().unwrap().as_socket().unwrap().is_ipv6();
		let recv_v6 = recv.local_addr().unwrap().as_socket().unwrap().is_ipv6();
		let mut addresses = vec![meta.addr.ip()];
		// Not populated on every OS. See `RecvMeta::dst_ip` for details.
		if let Some(addr) = meta.dst_ip {
			addresses.push(addr);
		}
		for addr in addresses {
			match (send_v6, recv_v6) {
				(_, false) => assert_eq!(addr, Ipv4Addr::LOCALHOST),
				// Windows gives us real IPv4 addrs, whereas *nix use IPv6-mapped IPv4
				// addrs. Canonicalize to IPv6-mapped for robustness.
				(false, true) => {
					assert_eq!(ip_to_v6_mapped(addr), Ipv4Addr::LOCALHOST.to_ipv6_mapped())
				}
				(true, true) => assert!(addr == Ipv6Addr::LOCALHOST || addr == Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
			}
		}

		let ipv4_or_ipv4_mapped_ipv6 = match transmit.destination.ip() {
			IpAddr::V4(_) => true,
			IpAddr::V6(a) => a.to_ipv4_mapped().is_some(),
		};

		// On Android API level <= 25 the IPv4 `IP_TOS` control message is
		// not supported and thus ECN bits can not be received.
		if ipv4_or_ipv4_mapped_ipv6
			&& cfg!(target_os = "android")
			&& std::env::var("API_LEVEL")
				.ok()
				.and_then(|v| v.parse::<u32>().ok())
				.expect("API_LEVEL environment variable to be set on Android")
				<= 25
		{
			assert_eq!(meta.ecn, None);
		} else {
			assert_eq!(meta.ecn, transmit.ecn);
		}

		// On Linux and Android, we expect the kernel to provide a receive timestamp
		// since we explicitly enabled `SO_TIMESTAMPNS`.
		#[cfg(any(target_os = "linux", target_os = "android"))]
		{
			assert!(
				meta.timestamp.is_some(),
				"Kernel timestamp should be present on Linux/Android"
			);
			assert!(
				meta.timestamp.unwrap() > Duration::ZERO,
				"Kernel timestamp should be non-zero"
			);
		}

		// On other platforms, the timestamp should remain `None`.
		#[cfg(not(any(target_os = "linux", target_os = "android")))]
		{
			assert!(meta.timestamp.is_none());
		}
	}
	assert_eq!(datagrams, expected_datagrams);
}

fn ip_to_v6_mapped(x: IpAddr) -> IpAddr {
	match x {
		IpAddr::V4(x) => IpAddr::V6(x.to_ipv6_mapped()),
		IpAddr::V6(_) => x,
	}
}

#[test]
#[cfg(apple)]
fn sndbuf_cmsg_boundary() {
	let send = Socket::from(UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap());
	let recv = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
	let dst = recv.local_addr().unwrap();
	send.set_nonblocking(true).unwrap();

	let _ = send.set_send_buffer_size(9216);
	let sndbuf = send.send_buffer_size().unwrap();
	let clen = tclass_cmsg_space();

	let payload = vec![0u8; sndbuf];
	for attempt in 1..=3 {
		match raw_send_with_tclass_cmsg(&send, dst, &payload) {
			Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_writable(&send),
			other => {
				panic!("expected macOS SO_SNDBUF/cmsg kernel bug to reproduce on attempt {attempt}, got {other:?}")
			}
		}
	}

	let state = UdpSocketState::new((&send).into()).unwrap();
	assert_min_sndbuf_enforced(&state, &send, dst, clen);
}

/// Asserts `UdpSocketState`'s `SO_SNDBUF` floor holds on `send`.
#[cfg(apple)]
fn assert_min_sndbuf_enforced(state: &UdpSocketState, send: &Socket, dst: SocketAddr, clen: usize) {
	let sndbuf = send.send_buffer_size().unwrap();
	assert!(sndbuf >= 65535 + clen);

	let transmit = Transmit {
		destination: dst,
		ecn: Some(EcnCodepoint::Ect0),
		contents: &vec![0u8; 60_000],
		segment_size: None,
		src_ip: None,
	};
	match state.try_send(send.into(), &transmit) {
		Ok(()) => {}
		Err(e) if e.raw_os_error() == Some(libc::EMSGSIZE) => {}
		Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
			panic!("regressed: permanently stuck EWOULDBLOCK sending a large datagram")
		}
		Err(e) => panic!("unexpected error: {e}"),
	}
}

/// Sends `payload` with an `IPV6_TCLASS` cmsg attached via `Socket::sendmsg`.
#[cfg(apple)]
fn raw_send_with_tclass_cmsg(sock: &Socket, dst: SocketAddr, payload: &[u8]) -> io::Result<()> {
	let addr = socket2::SockAddr::from(dst);
	let iov = [IoSlice::new(payload)];

	let mut cbuf = AlignedCmsgBuf([0u8; 32]); // room for one aligned c_int cmsg
	let mut scratch: libc::msghdr = unsafe { std::mem::zeroed() };
	scratch.msg_control = cbuf.0.as_mut_ptr() as *mut _;
	scratch.msg_controllen = tclass_cmsg_space() as _;
	unsafe {
		let cmsg = libc::CMSG_FIRSTHDR(&scratch);
		(*cmsg).cmsg_level = libc::IPPROTO_IPV6;
		(*cmsg).cmsg_type = libc::IPV6_TCLASS;
		(*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as _) as _;
		std::ptr::write(
			libc::CMSG_DATA(cmsg) as *mut libc::c_int,
			EcnCodepoint::Ect0 as libc::c_int,
		);
	}

	let msg = MsgHdr::new()
		.with_addr(&addr)
		.with_buffers(&iov)
		.with_control(&cbuf.0[..tclass_cmsg_space()]);
	sock.sendmsg(&msg, 0).map(|_| ())
}

/// Blocks (via `poll()`) until `sock` reports `POLLOUT`, or panics after 2s.
#[cfg(apple)]
fn wait_writable(sock: &Socket) {
	let mut pfd = libc::pollfd {
		fd: sock.as_raw_fd(),
		events: libc::POLLOUT,
		revents: 0,
	};
	let n = unsafe { libc::poll(&mut pfd, 1, 2000) };
	assert!(n != 0, "poll() itself timed out waiting for POLLOUT");
}

#[cfg(apple)]
fn tclass_cmsg_space() -> usize {
	unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as _) as usize }
}

#[cfg(apple)]
#[repr(align(8))]
struct AlignedCmsgBuf([u8; 32]);
