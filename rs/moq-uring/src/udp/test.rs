use super::*;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4};

#[test]
fn single_segment_does_not_attach_gso_metadata() {
	assert_eq!(gso_segment(true, 1, 1200), None);
	assert_eq!(gso_segment(true, 2, 1200), Some(1200));
	assert_eq!(gso_segment(true, 2, usize::from(u16::MAX) + 1), None);
}

#[test]
#[tracing_test::traced_test]
fn throttles_truncated_receives_and_reports_suppressed_drops() {
	let mut clock = kio::clock::Manual::new();
	let warnings = RecvWarnings::default();
	let receive = |flags, now| {
		// SAFETY: all-zero is valid for these C headers. No pointer is dereferenced.
		let mut one: OneshotRecv = unsafe { std::mem::zeroed() };
		one.hdr.msg_flags = flags;
		let cqe = Cqe {
			user_data: 0,
			result: 1,
			flags: 0,
		};
		let (bid, packet) = on_recv_oneshot(&warnings, one, cqe, now).unwrap();
		assert_eq!(bid, 0);
		assert!(packet.is_none());
	};
	receive(libc::MSG_TRUNC, clock.now());
	for _ in 0..999 {
		receive(libc::MSG_CTRUNC, clock.now());
	}
	clock.advance(LOST_LOG_INTERVAL - Duration::from_nanos(1));
	receive(0, clock.now()); // Missing source address shares the same budget.
	clock.advance(Duration::from_nanos(1));
	receive(libc::MSG_TRUNC, clock.now());
	clock.advance(LOST_LOG_INTERVAL);
	receive(0, clock.now());
	logs_assert(|lines| {
		let warnings: Vec<_> = lines
			.iter()
			.filter(|line| line.contains("dropping malformed UDP receive"))
			.collect();
		assert_eq!(warnings.len(), 3);
		assert!(warnings[0].contains("truncated oneshot receive") && warnings[0].contains("dropped=1 suppressed=0"));
		assert!(warnings[1].contains("dropped=1002 suppressed=1000"));
		assert!(
			warnings[2].contains("unparseable oneshot source address")
				&& warnings[2].contains("dropped=1003 suppressed=0")
		);
		Ok(())
	});
}

#[test]
fn oneshot_zero_source_port_is_dropped() {
	let warnings = RecvWarnings::default();
	// SAFETY: all-zero is valid for these C headers. No pointer is dereferenced.
	let mut one: OneshotRecv = unsafe { std::mem::zeroed() };
	let addr = libc::sockaddr_in {
		sin_family: libc::AF_INET as _,
		sin_port: 0,
		sin_addr: libc::in_addr {
			s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
		},
		sin_zero: [0; 8],
	};
	// SAFETY: `one.name` is an in-place address buffer large enough for sockaddr_in.
	unsafe { (&raw mut one.name).cast::<libc::sockaddr_in>().write(addr) };
	one.hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as _;
	one.hdr.msg_controllen = 0;
	let cqe = Cqe {
		user_data: 0,
		result: 1,
		flags: 0,
	};
	assert!(
		on_recv_oneshot(&warnings, one, cqe, kio::clock::Instant::ZERO)
			.unwrap()
			.1
			.is_none()
	);
}

/// One `UDP_GRO` control message carrying `size`.
fn gro(size: libc::c_int) -> Vec<u8> {
	// SAFETY: CMSG_SPACE accepts any nonnegative payload size.
	let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as _) } as usize;
	let mut control = vec![0u8; space];
	let header = libc::cmsghdr {
		// SAFETY: CMSG_LEN accepts this valid payload size.
		cmsg_len: unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as _) } as _,
		cmsg_level: libc::SOL_UDP,
		cmsg_type: libc::UDP_GRO,
	};
	// SAFETY: zero-length ancillary data has a valid fixed header size.
	let header_len = unsafe { libc::CMSG_LEN(0) } as usize;
	// SAFETY: `control` holds a header plus an int.
	unsafe {
		control.as_mut_ptr().cast::<libc::cmsghdr>().write_unaligned(header);
		control
			.as_mut_ptr()
			.add(header_len)
			.cast::<libc::c_int>()
			.write_unaligned(size);
	}
	control
}

/// One control message of `level`/`kind` carrying `value`.
fn cmsg<T>(level: libc::c_int, kind: libc::c_int, value: T) -> Vec<u8> {
	let mut control = vec![0u8; cmsg_space(std::mem::size_of::<T>())];
	let header = libc::cmsghdr {
		// SAFETY: CMSG_LEN accepts this valid payload size.
		cmsg_len: unsafe { libc::CMSG_LEN(std::mem::size_of::<T>() as _) } as _,
		cmsg_level: level,
		cmsg_type: kind,
	};
	// SAFETY: zero-length ancillary data has a valid fixed header size.
	let header_len = unsafe { libc::CMSG_LEN(0) } as usize;
	// SAFETY: `control` holds a header plus a `T`.
	unsafe {
		control.as_mut_ptr().cast::<libc::cmsghdr>().write_unaligned(header);
		control.as_mut_ptr().add(header_len).cast::<T>().write_unaligned(value);
	}
	control
}

/// The most a receive carries for each family, including a v4-mapped
/// datagram on a v6 socket, fits the buffer and parses whole.
#[test]
fn the_full_receive_control_set_fits_and_parses() {
	let v4 = Ipv4Addr::new(127, 0, 0, 2);
	let v6 = Ipv6Addr::new(0xfd6d, 0x6f71, 0, 0, 0, 0, 0, 2);
	let in_pktinfo = libc::in_pktinfo {
		ipi_ifindex: 1,
		// The route's preferred source, which must not be read as the destination.
		ipi_spec_dst: libc::in_addr {
			s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
		},
		ipi_addr: libc::in_addr {
			s_addr: u32::from_ne_bytes(v4.octets()),
		},
	};
	let in6_pktinfo = |ip: Ipv6Addr| libc::in6_pktinfo {
		ipi6_addr: libc::in6_addr { s6_addr: ip.octets() },
		ipi6_ifindex: 1,
	};
	let ect0 = Ecn::Ect0 as u8;
	let stamp = libc::timespec {
		tv_sec: 1_700_000_000,
		tv_nsec: 123_456_789,
	};
	let stamped = || cmsg(libc::SOL_SOCKET, libc::SCM_TIMESTAMPNS, stamp);
	let cases: [(Vec<Vec<u8>>, IpAddr); 3] = [
		(
			vec![
				gro(1200),
				stamped(),
				cmsg(libc::IPPROTO_IP, libc::IP_PKTINFO, in_pktinfo),
				cmsg(libc::IPPROTO_IP, libc::IP_TOS, ect0),
			],
			v4.into(),
		),
		(
			vec![
				gro(1200),
				stamped(),
				cmsg(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, in6_pktinfo(v6)),
				cmsg(libc::IPPROTO_IPV6, libc::IPV6_TCLASS, libc::c_int::from(ect0)),
			],
			v6.into(),
		),
		(
			vec![
				gro(1200),
				stamped(),
				cmsg(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, in6_pktinfo(v4.to_ipv6_mapped())),
				cmsg(libc::IPPROTO_IP, libc::IP_TOS, ect0),
			],
			v4.to_ipv6_mapped().into(),
		),
	];
	for (messages, dst_ip) in cases {
		let control = messages.concat();
		assert!(control.len() <= CONTROL_LEN, "{} > {CONTROL_LEN}", control.len());
		let meta = RecvMeta::parse(&control);
		assert_eq!(meta.stride, Some(1200));
		assert_eq!(meta.ecn, Some(Ecn::Ect0));
		assert_eq!(meta.dst_ip, Some(dst_ip));
		assert_eq!(
			meta.timestamp,
			Some(Wall::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789))
		);
	}
}

#[test]
fn a_zero_gro_size_is_no_stride() {
	assert_eq!(RecvMeta::parse(&gro(1200)).stride, Some(1200));
	assert_eq!(RecvMeta::parse(&gro(0)).stride, None);
}

/// A malformed length after a valid message ends the walk with that message.
#[test]
fn malformed_control_lengths_preserve_valid_prefix() {
	let prefix = gro(1200);
	let suffix = gro(900);
	// SAFETY: zero is a valid payload length for computing the header size.
	let header_len = unsafe { libc::CMSG_LEN(0) } as usize;
	for length in [0, header_len - 1, suffix.len() + 1, usize::MAX] {
		let mut control = [prefix.as_slice(), suffix.as_slice()].concat();
		// SAFETY: the suffix contains a complete header, written without assuming alignment.
		unsafe {
			let pointer = control.as_mut_ptr().add(prefix.len()).cast::<libc::cmsghdr>();
			let mut header = pointer.read_unaligned();
			header.cmsg_len = length;
			pointer.write_unaligned(header);
		}
		assert_eq!(RecvMeta::parse(&control).stride, Some(1200));
	}
}

/// Round-trip an address through the kernel wire encoding.
fn roundtrip(addr: SocketAddr) -> Option<SocketAddr> {
	// SAFETY: all-zero is a valid sockaddr_storage.
	let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
	let len = encode_addr(addr, &mut storage) as usize;
	// SAFETY: encode_addr wrote `len` bytes into `storage`.
	let name = unsafe { std::slice::from_raw_parts((&raw const storage).cast::<u8>(), len) };
	decode_addr(name)
}

#[test]
fn addr_roundtrip_v4() {
	let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 4443));
	assert_eq!(roundtrip(addr), Some(addr));
}

#[test]
fn addr_roundtrip_v6_keeps_scope_and_flow() {
	let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
	let addr = SocketAddr::V6(SocketAddrV6::new(ip, 4443, 0x12345, 3));
	assert_eq!(roundtrip(addr), Some(addr));
}

/// A receive pool with nothing allocated yet and a ring of its own.
fn empty_rx() -> Rx {
	Rx {
		bufs: Vec::new(),
		// Never registered, so this one is ours alone to publish into.
		ring: Some(BufRing::new(64, 0)),
		// SAFETY: all-zero is valid for `msghdr`, and nothing reads it here.
		hdr: Box::new(unsafe { std::mem::zeroed() }),
		queue: VecDeque::new(),
		waiters: kio::WaiterList::new(),
		armed: None,
		starved: false,
		error: None,
		unreachable: None,
	}
}

/// A recorded `ENOBUFS` outlives the buffer that recycled after it: the
/// kernel ran the pool dry, so the pool is too shallow however full the
/// ring looks by the time the re-arm gets to it. Growing off the ring's
/// state alone leaves a bursting socket re-arming at its floor forever.
#[test]
fn a_recycled_buffer_does_not_mask_a_recorded_starvation() {
	let config = Config::default();
	let mut rx = empty_rx();
	grow_rx(&mut rx, &config, &Counters::default());
	assert!(!should_grow(&rx, true), "a buffer is in the ring");

	rx.starved = true;
	assert!(should_grow(&rx, true), "the kernel ran dry, recycle or not");
	assert!(should_grow(&rx, false), "and the oneshot path reads it too");
}

/// A starved receive pool doubles into its ceiling, offering every new
/// buffer to the kernel as it goes.
#[test]
fn the_receive_pool_doubles_to_its_ceiling() {
	let config = Config {
		rx_buffers_max: 40,
		..Default::default()
	};
	let mut rx = empty_rx();
	let metrics = std::sync::Arc::new(Counters::default());

	for expected in [1u16, 2, 4, 8, 16, 32, 40] {
		assert!(
			grow_rx(&mut rx, &config, &metrics),
			"growth stopped short of {expected}"
		);
		assert_eq!(rx.bufs.len(), usize::from(expected));
		// Every buffer reaches the kernel exactly once.
		assert_eq!(rx.ring.as_ref().expect("ring").tail, expected);
	}
	assert!(!grow_rx(&mut rx, &config, &metrics), "grew past the ceiling");
	assert_eq!(
		crate::metrics::Metrics::from_counters(metrics).snapshot().rx_pool_bytes,
		40 * config.rx_buffer_len as u64,
		"the gauge holds every buffer once"
	);
}

/// The pool gauges sum every live socket on the worker: each adds its
/// starting pools and its growth, counts the buffers it lends out, and
/// takes all of it back when it drops, unread packets included.
#[test]
fn pool_gauges_sum_live_sockets() {
	let mut worker = match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring socket test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let handle = worker.handle();
	let config = Config::default();
	let rx_len = config.rx_buffer_len as u64;
	let tx_len = config.tx_buffer_len as u64;
	let bind = || UdpSocket::bind("127.0.0.1:0").expect("bind");
	let a = handle.udp(bind(), config.clone()).expect("socket a");
	let b = handle.udp(bind(), config.clone()).expect("socket b");
	let peer = UdpSocket::bind("127.0.0.1:0").expect("peer");
	let snapshot = || handle.metrics().snapshot();

	let start = snapshot();
	assert_eq!(start.rx_pool_bytes, 2 * u64::from(INITIAL_RX_BUFFERS) * rx_len);
	assert_eq!(start.tx_pool_bytes, 2 * u64::from(INITIAL_TX_BUFFERS) * tx_len);
	assert_eq!((start.rx_pool_in_use_bytes, start.tx_pool_in_use_bytes), (0, 0));

	worker
		.block_on(async {
			// Wait for a gauge to reach `want`, while the worker reaps completions.
			let handle = &handle;
			let settle = |read: fn(&crate::metrics::Snapshot) -> u64, want: u64| async move {
				for _ in 0..1000 {
					if read(&handle.metrics().snapshot()) == want {
						return;
					}
					crate::Timer::after(handle, std::time::Duration::from_millis(1))
						.wait()
						.await;
				}
				panic!(
					"gauge stuck at {} instead of {want}",
					read(&handle.metrics().snapshot())
				);
			};

			// One more send buffer than `a` starts with doubles its pool.
			let mut held = Vec::new();
			for _ in 0..=INITIAL_TX_BUFFERS {
				held.push(a.acquire().await.expect("send buffer"));
			}
			let grown = snapshot();
			assert_eq!(grown.tx_pool_bytes, 3 * u64::from(INITIAL_TX_BUFFERS) * tx_len);
			assert_eq!(grown.tx_pool_in_use_bytes, held.len() as u64 * tx_len);
			// Sent or dropped unsent, a buffer stops counting once it is back.
			let mut sent = held.pop().expect("held");
			sent.extend_from_slice(b"sent");
			sent.send(Transmit::new(peer.local_addr().expect("peer addr"), 4))
				.expect("staged");
			drop(held);
			settle(|snap| snap.tx_pool_in_use_bytes, 0).await;

			// A packet holds its buffer until dropped.
			peer.send_to(b"held", b.local_addr().expect("addr")).expect("send");
			let packet = b.recv().await.expect("packet");
			assert_eq!(snapshot().rx_pool_in_use_bytes, rx_len);
			drop(packet);
			assert_eq!(snapshot().rx_pool_in_use_bytes, 0);

			// Dropping `a` takes back its grown pools and nothing of `b`'s.
			let gone = a.downgrade();
			drop(a);
			settle(|snap| snap.tx_pool_bytes, u64::from(INITIAL_TX_BUFFERS) * tx_len).await;
			assert!(gone.upgrade().is_none());
			assert_eq!(snapshot().rx_pool_bytes, u64::from(INITIAL_RX_BUFFERS) * rx_len);

			// Including a buffer whose packet was queued but never read.
			peer.send_to(b"unread", b.local_addr().expect("addr")).expect("send");
			settle(|snap| snap.rx_pool_in_use_bytes, rx_len).await;
			drop(b);
			settle(|snap| snap.rx_pool_bytes, 0).await;
		})
		.expect("worker");
	let end = snapshot();
	assert_eq!(
		(
			end.rx_pool_bytes,
			end.rx_pool_in_use_bytes,
			end.tx_pool_bytes,
			end.tx_pool_in_use_bytes
		),
		(0, 0, 0, 0)
	);
}

/// Every errno is either loss, a destination, the socket, or teardown, and only the errors
/// meaning the socket itself is gone fail it.
#[test]
fn send_errors_fail_the_socket_only_when_it_is_gone() {
	for code in [libc::EBADF, libc::ENOTSOCK, libc::EFAULT] {
		assert_eq!(SendFailure::of(code), SendFailure::Socket, "{code}");
	}
	for code in [libc::ENETUNREACH, libc::EHOSTUNREACH, libc::ENETDOWN] {
		assert_eq!(SendFailure::of(code), SendFailure::Unreachable, "{code}");
	}
	for code in [
		libc::EPERM,
		libc::EACCES,
		libc::ENOMEM,
		libc::ENOBUFS,
		libc::EMSGSIZE,
		libc::ECONNREFUSED,
		libc::EAGAIN,
		libc::EINVAL,
		libc::EIO,
	] {
		assert_eq!(SendFailure::of(code), SendFailure::Lost, "{code}");
	}
	assert_eq!(SendFailure::of(libc::ECANCELED), SendFailure::Cancelled);
}

/// A send that completes with a recoverable error, or short, costs that packet: the socket
/// it shares with every other connection on the worker keeps sending. An error that means
/// the socket is gone still fails it.
#[test]
fn a_failed_send_costs_only_its_packet() {
	let mut worker = match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring socket test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let handle = worker.handle();
	let peer = std::net::UdpSocket::bind("127.0.0.1:0").expect("peer");
	peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
		.expect("timeout");
	let to = peer.local_addr().expect("peer addr");
	let io = UdpSocket::bind("127.0.0.1:0").expect("bind");
	let sock = handle.udp(io, Config::default()).expect("socket");

	let lost = [
		libc::EPERM,
		libc::EACCES,
		libc::ENOMEM,
		libc::ENOBUFS,
		libc::EMSGSIZE,
		libc::EINVAL,
	];
	let err = worker
		.block_on(async {
			for code in lost {
				let mut tx = sock.acquire().await.expect("a lost send keeps the socket");
				tx.extend_from_slice(b"lost");
				on_send(
					tx.fake_send(to, Payload::Data),
					Cqe {
						user_data: 0,
						result: -code,
						flags: 0,
					},
				);
			}
			let mut tx = sock.acquire().await.expect("a short send keeps the socket");
			tx.extend_from_slice(b"short");
			on_send(
				tx.fake_send(to, Payload::Data),
				Cqe {
					user_data: 0,
					result: 2,
					flags: 0,
				},
			);

			// Still sending: a real datagram reaches the peer.
			let mut tx = sock.acquire().await.expect("send buffer");
			tx.extend_from_slice(b"alive");
			tx.send(Transmit::new(to, 5)).expect("staged");
			// Let the worker submit it and reap its completion.
			for _ in 0..1000 {
				if sock.shared.tx.borrow().bufs.iter().all(|buf| buf.in_flight == 0) {
					break;
				}
				crate::Timer::after(&handle, std::time::Duration::from_millis(1))
					.wait()
					.await;
			}

			let mut tx = sock.acquire().await.expect("send buffer");
			tx.extend_from_slice(b"gone");
			on_send(
				tx.fake_send(to, Payload::Data),
				Cqe {
					user_data: 0,
					result: -libc::EBADF,
					flags: 0,
				},
			);
			sock.acquire().await.expect_err("a socket-gone error fails the socket")
		})
		.expect("worker");
	assert_eq!(err.raw_os_error(), Some(libc::EBADF), "{err}");

	let mut buf = [0u8; 16];
	let (len, _) = peer.recv_from(&mut buf).expect("the healthy send arrived");
	assert_eq!(&buf[..len], b"alive");
}

/// A source address that is no longer local fails a GSO train with `EINVAL`, like a route
/// that cannot segment, but its unsegmented resend fails too. That costs only its packets:
/// segmentation stays on for every other connection sharing the socket.
#[test]
fn a_stale_source_keeps_segmentation() {
	let mut worker = match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring socket test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let handle = worker.handle();
	let peer = std::net::UdpSocket::bind("[::1]:0").expect("peer");
	peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
		.expect("timeout");
	let to = peer.local_addr().expect("peer addr");
	let io = UdpSocket::bind("[::]:0").expect("bind");
	let sock = handle.udp(io, Config::default()).expect("socket");
	assert!(sock.shared.gso.get(), "the test needs GSO to start on");

	worker
		.block_on(async {
			// Wait for every staged send to complete.
			let settle = || async {
				for _ in 0..1000 {
					if sock.shared.tx.borrow().bufs.iter().all(|buf| buf.in_flight == 0) {
						break;
					}
					crate::Timer::after(&handle, std::time::Duration::from_millis(1))
						.wait()
						.await;
				}
			};

			let mut tx = sock.acquire().await.expect("send buffer");
			tx.resize(2 * 1200, 1);
			let mut stale = Transmit::new(to, 1200);
			// A documentation address, never assigned to this host.
			stale.src_ip = Some(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into());
			tx.send(stale).expect("staged");
			settle().await;
			assert!(sock.shared.gso.get(), "a stale source halted segmentation");

			let mut tx = sock.acquire().await.expect("a stale source keeps the socket");
			tx.resize(2 * 1200, 2);
			tx.send(Transmit::new(to, 1200)).expect("staged");
			settle().await;
		})
		.expect("worker");
	let mut buf = [0u8; 2048];
	for _ in 0..2 {
		let (len, _) = peer.recv_from(&mut buf).expect("the healthy train arrived");
		assert_eq!(&buf[..len], &[2; 1200][..]);
	}
	// The stale train, its two resends, then the healthy train as one train.
	assert_eq!(handle.metrics().snapshot().tx_sends, 4);
}

/// With nothing routing unreachable reports, a send that finds no route
/// fails later sends instead of queueing a report nobody will collect.
/// Linux refuses a v4-mapped destination on an IPv6-only socket with
/// `ENETUNREACH`.
#[test]
fn a_raw_socket_sees_an_unreachable_send_fail() {
	use nix::sys::socket::{AddressFamily, SockFlag, SockType, SockaddrIn6, bind, setsockopt, socket, sockopt};

	let mut worker = match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring socket test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let handle = worker.handle();
	let fd = socket(AddressFamily::Inet6, SockType::Datagram, SockFlag::empty(), None).expect("socket");
	setsockopt(&fd, sockopt::Ipv6V6Only, &true).expect("IPV6_V6ONLY");
	let local: SocketAddrV6 = "[::1]:0".parse().expect("addr");
	bind(fd.as_raw_fd(), &SockaddrIn6::from(local)).expect("bind");
	let sock = handle.udp(UdpSocket::from(fd), Config::default()).expect("socket");

	let err = worker
		.block_on(async {
			let mut tx = sock.acquire().await.expect("send buffer");
			tx.extend_from_slice(b"lost");
			tx.send(Transmit::new(
				SocketAddr::new(Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(), 1),
				4,
			))
			.expect("staged");
			// The failure lands with the send's completion, a worker turn later.
			for _ in 0..1000 {
				match sock.acquire().await {
					Ok(tx) => drop(tx),
					Err(err) => return err,
				}
				crate::Timer::after(&handle, std::time::Duration::from_millis(1))
					.wait()
					.await;
			}
			panic!("the unreachable send never failed the socket");
		})
		.expect("worker");
	assert_eq!(err.kind(), io::ErrorKind::NetworkUnreachable, "{err}");
	assert!(sock.shared.rx.borrow().unreachable.is_none(), "nothing queued");
}

/// A worker, or `None` (outside strict CI) on a kernel that cannot run one.
fn worker() -> Option<crate::Worker> {
	match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => Some(worker),
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring socket test: {reason}");
			None
		}
		Err(err) => panic!("worker setup failed: {err}"),
	}
}

fn bind() -> UdpSocket {
	UdpSocket::bind("127.0.0.1:0").expect("bind")
}

fn oneshot() -> Config {
	Config {
		multishot: false,
		..Default::default()
	}
}

/// The worker's shared core, reached through a socket that takes no
/// buffer group id.
fn core(handle: &crate::Handle) -> (Socket, Rc<Shared>) {
	let sock = handle.udp(bind(), oneshot()).expect("oneshot socket");
	let shared = sock.owner().upgrade().expect("worker");
	(sock, shared)
}

/// Drive `worker` until every kernel operation has let go of `sock`.
fn release(worker: &mut crate::Worker, sock: std::rc::Weak<SockShared>) {
	worker
		.block_on(std::future::poll_fn(|cx| {
			if sock.upgrade().is_none() {
				return Poll::Ready(());
			}
			cx.waker().wake_by_ref();
			Poll::Pending
		}))
		.expect("worker");
}

/// Fill the submission queue, so the next push has to enter the ring.
fn fill(shared: &Shared) {
	while !shared.ring.borrow_mut().submission().is_full() {
		let key = shared.insert(Op::Cancel);
		shared
			.push(&opcode::Nop::new().build().user_data(key))
			.expect("stage NOP");
	}
}

/// Only multishot sockets register a buffer ring, so only they take an id.
#[test]
fn a_oneshot_socket_takes_no_buffer_group_id() {
	let Some(worker) = worker() else { return };
	let (_sock, shared) = core(&worker.handle());
	let _more = worker.handle().udp(bind(), oneshot()).expect("oneshot socket");
	assert_eq!(shared.bgids.borrow().next, 0);
}

/// Churn past the id space reuses the id the kernel released, and a socket
/// beyond every live id fails to open instead of panicking.
#[test]
fn socket_churn_reuses_buffer_group_ids() {
	let Some(mut worker) = worker() else { return };
	let handle = worker.handle();
	let (_core, shared) = core(&handle);
	// Every id below the last names a live ring.
	shared.bgids.borrow_mut().next = u32::from(u16::MAX);

	for _ in 0..3 {
		let sock = handle.udp(bind(), Config::default()).expect("multishot socket");
		assert!(
			shared.bgids.borrow().free.is_empty(),
			"{:?}",
			shared.bgids.borrow().free
		);
		let err = handle.udp(bind(), Config::default()).expect_err("every id is live");
		// The cause sits in the source chain; `Error::Io` displays only its kind.
		let chain = std::iter::successors(Some(&err as &dyn std::error::Error), |err| err.source())
			.map(ToString::to_string)
			.collect::<Vec<_>>()
			.join(": ");
		assert!(chain.contains("buffer group id"), "{chain}");

		let weak = sock.downgrade();
		drop(sock);
		release(&mut worker, weak);
		assert_eq!(shared.bgids.borrow().free, [u16::MAX]);
		assert_eq!(shared.bgids.borrow().next, u32::from(u16::MAX) + 1);
	}
}

/// A registration the kernel refuses hands its id straight back.
#[test]
fn a_failed_registration_returns_its_buffer_group_id() {
	let Some(worker) = worker() else { return };
	let handle = worker.handle();
	let (_core, shared) = core(&handle);

	// Hold id 0 outside the pool, so the socket's registration collides.
	let held = BufRing::new(1, 0);
	// SAFETY: `held` outlives its registration, which ends below.
	unsafe {
		shared
			.ring
			.borrow()
			.submitter()
			.register_buf_ring_with_flags(held.ptr.as_ptr() as u64, 1, 0, 0)
			.expect("register");
	}
	let err = handle.udp(bind(), Config::default()).expect_err("id 0 is taken");
	assert!(
		matches!(&err, Error::Io(err) if err.raw_os_error() == Some(libc::EEXIST)),
		"{err}"
	);
	assert_eq!(shared.bgids.borrow().free, [0]);

	shared
		.ring
		.borrow()
		.submitter()
		.unregister_buf_ring(0)
		.expect("unregister");
	drop(held);
	let _sock = handle.udp(bind(), Config::default()).expect("id 0 is free");
	assert!(shared.bgids.borrow().free.is_empty());
	assert_eq!(shared.bgids.borrow().next, 1);
}

/// A dropped socket that cannot stage its cancel fails the worker's next
/// turn, rather than leaving the receive armed in silence.
#[test]
fn a_failed_cancel_fails_the_next_turn() {
	let Some(mut worker) = worker() else { return };
	let handle = worker.handle();
	let (_core, shared) = core(&handle);
	let sock = handle.udp(bind(), Config::default()).expect("multishot socket");
	let weak = sock.downgrade();

	fill(&shared);
	shared.enter_faults.borrow_mut().push_back(libc::EBADF);
	drop(sock);
	assert!(weak.upgrade().is_some(), "the receive is still armed");

	// Even a future that is ready on its first poll cannot return past it.
	let err = worker
		.block_on(std::future::ready(()))
		.expect_err("the cancel failure surfaces");
	assert!(
		matches!(&err, Error::Io(err) if err.raw_os_error() == Some(libc::EBADF)),
		"{err}"
	);
	// Reported once, like any other ring failure.
	assert!(shared.failed.take().is_none());

	// Teardown still cancels the receive.
	drop(worker);
	assert!(weak.upgrade().is_none(), "teardown leaked the receive");
}

/// An enter interrupted by a signal is retried, not surfaced.
#[test]
fn an_interrupted_enter_is_retried() {
	let Some(worker) = worker() else { return };
	let (_core, shared) = core(&worker.handle());
	fill(&shared);
	shared.enter_faults.borrow_mut().push_back(libc::EINTR);

	let key = shared.insert(Op::Cancel);
	shared
		.push(&opcode::Nop::new().build().user_data(key))
		.expect("an interrupted enter retries");
	assert!(shared.enter_faults.borrow().is_empty());
	assert_eq!(shared.ring.borrow_mut().submission().len(), 1);
}

/// A send the route refuses as too large is news unless it was an MTU probe, which PLPMTUD
/// expects to lose on a path that cannot carry it: only the data send counts as oversized.
#[test]
fn only_an_mtu_probe_may_be_too_large_quietly() {
	let mut worker = match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring socket test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let handle = worker.handle();
	let to = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
	let io = UdpSocket::bind("127.0.0.1:0").expect("bind");
	let sock = handle.udp(io, Config::default()).expect("socket");
	let oversized = || handle.metrics().snapshot().tx_oversized;

	worker
		.block_on(async {
			for (payload, counted) in [(Payload::MtuProbe, 0), (Payload::Data, 1)] {
				let mut tx = sock.acquire().await.expect("an oversized send keeps the socket");
				tx.extend_from_slice(b"oversized");
				on_send(
					tx.fake_send(to, payload),
					Cqe {
						user_data: 0,
						result: -libc::EMSGSIZE,
						flags: 0,
					},
				);
				assert_eq!(oversized(), counted, "{payload:?}");
			}
		})
		.expect("worker");
}

/// Answers hold only their share of the send pool, whatever they queue, so a connection
/// always finds a buffer, and each answer that completes makes room for one more.
#[test]
fn answers_leave_send_buffers_for_connections() {
	let Some(mut worker) = worker() else { return };
	let handle = worker.handle();
	let peer = bind();
	let to = peer.local_addr().expect("peer addr");
	// No deeper than the answers' share and one connection.
	let config = Config {
		tx_buffers_max: ANSWERS_MAX as u16 + 1,
		..Default::default()
	};
	let sock = handle.udp(bind(), config).expect("socket");
	let noop = kio::Waiter::noop();
	let answer = || match sock.poll_acquire_answer(&noop) {
		Poll::Ready(buf) => Some(buf.expect("live socket")),
		Poll::Pending => None,
	};

	let mut held: Vec<_> = (0..ANSWERS_MAX).map(|_| answer().expect("room")).collect();
	assert!(answer().is_none(), "answers took more than their share");
	let Poll::Ready(Ok(connection)) = sock.poll_acquire(&noop) else {
		panic!("answers drained the pool");
	};
	assert!(sock.poll_acquire(&noop).is_pending());

	// A connection's buffer coming back is not the answers' to take.
	drop(connection);
	assert!(answer().is_none());
	// Dropped unsent, and sent and completed, each give one back.
	drop(held.pop());
	held.push(answer().expect("a dropped answer frees its place"));
	let mut sent = held.pop().expect("held");
	sent.extend_from_slice(b"sent");
	drop(sent.fake_send(to, Payload::Answer));
	held.push(answer().expect("a completed answer frees its place"));
	assert!(answer().is_none());

	drop(held);
	assert_eq!(sock.shared.tx.borrow().answers, 0);
	worker.block_on(async {}).expect("worker");
}

/// Another stack's train of datagrams too large for the route fails, and its short last one
/// alone gets through. That proves nothing about segmentation, which stays on for the
/// connections, and an answer to an address with no route fails no one.
#[test]
fn a_bad_answer_costs_only_itself() {
	let Some(mut worker) = worker() else { return };
	let handle = worker.handle();
	let to = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
	let sock = handle.udp(bind(), Config::default()).expect("socket");
	sock.route_unreachable();
	worker
		.block_on(async {
			let answer = |code: i32| {
				let Poll::Ready(Ok(mut tx)) = sock.poll_acquire_answer(&kio::Waiter::noop()) else {
					panic!("a failed answer keeps the socket");
				};
				tx.extend_from_slice(b"answer");
				let mut op = tx.fake_send(to, Payload::Answer);
				op.resent = code == 0;
				let result = match code {
					0 => op.expect as i32,
					code => -code,
				};
				on_send(
					op,
					Cqe {
						user_data: 0,
						result,
						flags: 0,
					},
				);
			};
			answer(0);
			assert!(sock.shared.gso.get(), "a resent answer halted segmentation");
			answer(libc::ENETUNREACH);
			assert!(sock.take_unreachable().is_none(), "a connection heard of it");
			answer(libc::EMSGSIZE);
			sock.acquire().await.expect("the socket still sends");
		})
		.expect("worker");
	assert_eq!(handle.metrics().snapshot().tx_oversized, 1);
}

mod invariants;
