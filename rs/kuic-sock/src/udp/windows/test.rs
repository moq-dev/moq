use super::*;
use std::net::UdpSocket;

fn socket() -> (UdpSocket, UdpSocketState) {
	let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let state = UdpSocketState::new((&socket).into()).unwrap();
	(socket, state)
}

fn batch() -> Transmit<'static> {
	Transmit {
		destination: (Ipv4Addr::LOCALHOST, 4433).into(),
		ecn: Some(EcnCodepoint::Ect0),
		contents: b"abcdefgh",
		segment_size: Some(3),
		src_ip: Some(Ipv4Addr::LOCALHOST.into()),
		interface_index: None,
	}
}

#[test]
fn rejected_batch_preserves_datagrams_and_metadata() {
	let (sender, state) = socket();
	let (receiver, recv_state) = socket();
	receiver.set_nonblocking(false).unwrap();
	assert_eq!(recv_state.gro_segments(), 1);
	let transmit = Transmit {
		destination: receiver.local_addr().unwrap(),
		..batch()
	};
	for code in [WinSock::WSAEINVAL, WinSock::WSAEOPNOTSUPP, WinSock::WSAENOPROTOOPT] {
		state.max_gso_segments.store(3, Ordering::Relaxed);
		let mut attempts = 0;
		// Refuse just the offload, then send each datagram through Winsock.
		state
			.send_with(&transmit, |t| {
				attempts += 1;
				assert_eq!(t.src_ip, transmit.src_ip);
				assert_eq!(t.ecn, transmit.ecn);
				assert_eq!(t.destination, transmit.destination);
				if attempts == 1 {
					assert_eq!(t.segment_size, Some(3));
					return Err(io::Error::from_raw_os_error(code));
				}
				assert_eq!(t.segment_size, None);
				assert_eq!(state.max_gso_segments(), if attempts == 2 { 3 } else { 1 });
				state.try_send((&sender).into(), t)
			})
			.unwrap();
		assert_eq!(attempts, 4);
		assert_eq!(state.max_gso_segments(), 1);
		for expected in [b"abc".as_slice(), b"def", b"gh"] {
			let mut buf = [0; 8];
			let mut meta = [RecvMeta::default()];
			recv_state
				.recv((&receiver).into(), &mut [IoSliceMut::new(&mut buf)], &mut meta)
				.unwrap();
			assert_eq!(&buf[..meta[0].len], expected);
			assert_eq!(meta[0].addr, sender.local_addr().unwrap());
			if state.ecn_v4_supported && recv_state.ecn_v4_supported {
				assert_eq!(meta[0].ecn, transmit.ecn);
			}
		}
	}
}

#[test]
fn unrelated_send_failure_keeps_offload() {
	let (_socket, state) = socket();
	state.max_gso_segments.store(3, Ordering::Relaxed);
	for (size, code, expected) in [
		(Some(3), WinSock::WSAEINVAL, 2),
		(Some(3), WinSock::WSAEWOULDBLOCK, 1),
		(Some(8), WinSock::WSAEINVAL, 1),
		(None, WinSock::WSAENOPROTOOPT, 1),
	] {
		let mut attempts = 0;
		let transmit = Transmit {
			segment_size: size,
			..batch()
		};
		let err = state
			.send_with(&transmit, |_| {
				attempts += 1;
				Err(io::Error::from_raw_os_error(code))
			})
			.unwrap_err();
		assert_eq!(err.raw_os_error(), Some(code));
		assert_eq!(attempts, expected);
		assert_eq!(state.max_gso_segments(), 3);
	}
}

#[test]
fn backpressure_can_only_replay_a_batch_before_its_first_send() {
	let (_socket, state) = socket();
	for blocked in [0, 1, 2] {
		state.max_gso_segments.store(3, Ordering::Relaxed);
		let mut sent = 0;
		let error = state
			.send_with(&batch(), |t| {
				if t.segment_size.is_some() {
					return Err(io::Error::from_raw_os_error(WinSock::WSAEINVAL));
				}
				if sent == blocked {
					return Err(io::ErrorKind::WouldBlock.into());
				}
				sent += 1;
				Ok(())
			})
			.unwrap_err();
		assert_eq!(sent, blocked);
		assert_eq!(error.kind() == io::ErrorKind::WouldBlock, sent == 0);
		assert_eq!(state.max_gso_segments(), if sent == 0 { 3 } else { 1 });
	}
}

#[test]
fn configure_after_a_bind_narrows_a_dual_stack_socket() {
	use std::net::Ipv6Addr;

	for ip in [Ipv6Addr::LOCALHOST, Ipv4Addr::LOCALHOST.to_ipv6_mapped()] {
		let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None).unwrap();
		socket.set_only_v6(false).unwrap();
		socket.bind(&SocketAddr::from((ip, 0)).into()).unwrap();
		UdpSocketState::new((&socket).into()).unwrap();
	}
}

#[test]
fn either_family_without_df_disables_discovery() {
	let (_socket, mut state) = socket();
	for (level, name) in [
		(WinSock::IPPROTO_IP, WinSock::IP_DONTFRAGMENT),
		(WinSock::IPPROTO_IPV6, WinSock::IPV6_DONTFRAG),
	] {
		for code in [WinSock::WSAENOPROTOOPT, WinSock::WSAEOPNOTSUPP, WinSock::WSAEINVAL] {
			let result = state.configure(true, true, |l, n| {
				if (l, n) == (level, name) {
					return Err(io::Error::from_raw_os_error(code));
				}
				Ok(())
			});
			if code == WinSock::WSAEINVAL {
				assert_eq!(result.unwrap_err().raw_os_error(), Some(code));
			} else {
				result.unwrap();
				assert!(state.may_fragment());
			}
		}
	}
	state.configure(true, true, |_, _| Ok(())).unwrap();
	assert!(!state.may_fragment());
}

#[test]
fn invalid_source_is_rejected_and_port_zero_dropped() {
	let non_ip = socket2::SockAddr::unix("test").unwrap();
	assert_eq!(
		received_from(&non_ip, 42).unwrap_err().kind(),
		io::ErrorKind::InvalidData
	);
	for port in [0, 443] {
		let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
		assert_eq!(
			received_from(&addr.into(), 42).unwrap(),
			(addr, if port == 0 { 0 } else { 42 })
		);
	}
}
