use std::num::NonZeroU16;

fn n(count: u16) -> NonZeroU16 {
	NonZeroU16::new(count).unwrap()
}
thread_local! {
	/// A test's private lock directory in place of the shared one, which every
	/// test process on the host contends on.
	pub(super) static LOCK_DIR: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

use super::*;

/// An ephemeral loopback address.
const LOOPBACK: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

/// A socket on `addr` outside any group.
#[cfg(target_os = "linux")]
fn plain(addr: SocketAddr) -> UdpSocket {
	crate::bind::udp(crate::bind::Udp::new(addr)).unwrap()
}

/// A group of `count` on `addr` that leaves room for a successor.
#[cfg(target_os = "linux")]
fn room_for_two(addr: SocketAddr, count: NonZeroU16) -> Config {
	let mut config = Config::new(addr, count);
	config.handoff = true;
	config
}

/// 200 groups held on `host`, and their ports, each distinct.
#[cfg(target_os = "linux")]
fn hold(host: [u8; 4]) -> (Vec<Bound>, std::collections::HashSet<u16>) {
	let held: Vec<_> = (0..200)
		.map(|_| bind(SocketAddr::from((host, 0)), n(1)).unwrap())
		.collect();
	let ports: std::collections::HashSet<_> = held.iter().map(|group| group.addr().port()).collect();
	assert_eq!(ports.len(), held.len(), "two groups drew the same port");
	(held, ports)
}

/// The length of the connection IDs a sharded endpoint issues.
#[cfg(target_os = "linux")]
const CID_LEN: usize = 8;

/// A connection ID shaped like a sharded endpoint's (see [the
/// encoding](super#the-encoding)): the first byte randomized within the
/// member's stride, so nothing but the reduction can be steering, and the
/// non-SRT marker set.
#[cfg(target_os = "linux")]
fn cid(shard: &Shard) -> [u8; CID_LEN] {
	use rand::RngExt;
	let mut id: [u8; CID_LEN] = rand::random();
	let count = u32::from(shard.count());
	let stride = rand::rng().random_range(0..256 / count);
	id[0] = (stride * count + u32::from(shard.index())) as u8;
	id[3] |= 0x18;
	id
}

/// The steering filter names a member with one byte, so a group past 256 has
/// members it could never reach. Refused before anything binds.
#[test]
fn an_unaddressable_group_is_refused() {
	assert!(matches!(
		bind(LOOPBACK, n(MAX_SHARDS + 1)),
		Err(Error::Count { count: 257, max: 256 })
	));
}

/// Elsewhere the kernel cannot steer, so a group is refused at its first
/// member rather than served by a socket that silently balances nothing.
#[test]
#[cfg(not(target_os = "linux"))]
fn a_group_is_refused_off_linux() {
	let err = bind(LOOPBACK, n(2)).expect_err("steered a group off Linux");
	assert!(matches!(err, Error::Bind { index: 0, ref source } if source.kind() == io::ErrorKind::Unsupported));
}

/// The group hands out exactly the slots it was sized for, in order, every
/// one on the port the first member resolved.
#[test]
#[cfg(target_os = "linux")]
fn a_group_hands_out_every_slot_on_one_port() {
	const COUNT: u16 = 3;

	let mut group = bind(LOOPBACK, n(COUNT)).unwrap();
	assert_eq!(group.count(), COUNT);
	let addr = group.addr();
	assert_ne!(addr.port(), 0, "the group holds the port its first member bound");

	for index in 0..COUNT {
		let member = group.member().unwrap().expect("a socket per member");
		assert_eq!(
			member.shard(),
			Shard {
				index,
				count: COUNT,
				alone: None
			}
		);
		assert_eq!(member.into_inner().local_addr().unwrap(), addr);
	}
	assert!(group.member().unwrap().is_none(), "the group cannot be resized");
}

/// Which member received something, given every send targets exactly one.
#[cfg(target_os = "linux")]
fn receiver(group: &[UdpSocket]) -> Option<usize> {
	use std::os::fd::AsRawFd;

	// Block until a member is readable: the filter runs on the send, but the
	// datagram lands in the member's queue asynchronously.
	let mut fds: Vec<_> = group
		.iter()
		.map(|socket| libc::pollfd {
			fd: socket.as_raw_fd(),
			events: libc::POLLIN,
			revents: 0,
		})
		.collect();
	let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 5_000) };
	assert!(n >= 0, "poll failed: {}", std::io::Error::last_os_error());
	let mut buf = [0u8; 64];
	group.iter().position(|socket| socket.recv_from(&mut buf).is_ok())
}

/// Send `packet` to `addr` from a fresh source port, so nothing but its
/// connection ID can be steering it.
#[cfg(target_os = "linux")]
fn send(packet: &[u8], addr: SocketAddr) {
	let sender = plain(LOOPBACK);
	sender.send_to(packet, addr).unwrap();
}

/// A short header carrying `id`.
#[cfg(target_os = "linux")]
fn short(id: [u8; CID_LEN]) -> Vec<u8> {
	let mut packet = vec![0x40];
	packet.extend_from_slice(&id);
	packet
}

/// A long header of `first` byte and `version`, addressed to `id`.
#[cfg(target_os = "linux")]
fn long(first: u8, version: [u8; 4], id: [u8; CID_LEN]) -> Vec<u8> {
	let mut packet = vec![first, version[0], version[1], version[2], version[3], CID_LEN as u8];
	packet.extend_from_slice(&id);
	packet
}

#[cfg(target_os = "linux")]
const V1: [u8; 4] = [0, 0, 0, 1];
#[cfg(target_os = "linux")]
const V2: [u8; 4] = [0x6b, 0x33, 0x43, 0xcf];

/// Every packet a client sends with a connection ID the server chose.
#[cfg(target_os = "linux")]
fn chosen(id: [u8; CID_LEN]) -> [(&'static str, Vec<u8>); 3] {
	[
		("short", short(id)),
		("v1 handshake", long(0xe0, V1, id)),
		("v2 handshake", long(0xf0, V2, id)),
	]
}

/// Every packet a client sends with the connection ID it invented.
#[cfg(target_os = "linux")]
fn invented(id: [u8; CID_LEN]) -> [(&'static str, Vec<u8>); 4] {
	[
		("v1 initial", long(0xc0, V1, id)),
		("v1 0-rtt", long(0xd0, V1, id)),
		("v2 initial", long(0xd0, V2, id)),
		("v2 0-rtt", long(0xe0, V2, id)),
	]
}

/// Serve every member of `group`, non-blocking.
#[cfg(target_os = "linux")]
fn serve(group: &mut Bound) -> (Vec<UdpSocket>, Vec<Shard>) {
	let mut sockets = Vec::new();
	let mut shards = Vec::new();
	while let Some(member) = group.member().expect("clone retained socket") {
		assert_eq!(usize::from(member.worker()), sockets.len(), "workers count from zero");
		shards.push(member.shard());
		let socket = member.into_inner();
		socket.set_nonblocking(true).unwrap();
		sockets.push(socket);
	}
	(sockets, shards)
}

/// The whole point, end to end against a real kernel: a packet carrying a
/// member's connection ID has to reach that member and no other, and a client's
/// retransmitted Initial has to reach the same member as its first.
///
/// This is what the 4-tuple hash cannot do. Every packet here is sent from a
/// different ephemeral source port, so under the default hashing the landing
/// socket would be unrelated to the connection ID.
#[test]
#[cfg(target_os = "linux")]
fn a_connection_id_reaches_its_own_member() {
	const COUNT: u16 = 4;

	let mut group = bind(LOOPBACK, n(COUNT)).unwrap();
	let (sockets, shards) = serve(&mut group);
	let addr = group.addr();

	for (index, shard) in shards.into_iter().enumerate() {
		let id = cid(&shard);
		for (form, packet) in chosen(id).into_iter().chain(invented(id)) {
			send(&packet, addr);
			assert_eq!(
				receiver(&sockets),
				Some(index),
				"{form} for member {index} landed on the wrong socket"
			);
		}
	}
}

/// Two processes serving one port through a handoff, against a real kernel:
/// each keeps its own connections, the newest takes every new handshake, and
/// the predecessor leaving renumbers nothing.
#[test]
#[cfg(target_os = "linux")]
fn a_successor_serves_beside_its_predecessor() {
	const COUNT: u16 = 3;

	let config = room_for_two(LOOPBACK, n(COUNT));
	let mut old = config.bind().unwrap();
	let addr = old.addr();
	let (old_sockets, old_shards) = serve(&mut old);
	assert_eq!(old.count(), COUNT, "a process serves one generation");
	assert_eq!(
		old_shards,
		(0..COUNT)
			.map(|index| Shard {
				index,
				count: COUNT * 2,
				alone: Some(Arc::default()),
			})
			.collect::<Vec<_>>(),
		"the first process serves the first generation, named against both"
	);

	// An aborted handoff gives the same generation its reset permission back.
	let (_, alone) = old_shards[0].handoff().unwrap();
	assert!(alone.load(Ordering::Acquire));
	drop(old.handoff().unwrap());
	assert!(!alone.load(Ordering::Acquire));
	old.steering().unwrap().steer(Steer::Alone).unwrap();
	assert!(alone.load(Ordering::Acquire));

	// Until the successor steers, it receives nothing at all.
	let mut new = Bound::adopt(old.handoff().unwrap()).unwrap();
	let (new_sockets, new_shards) = serve(&mut new);
	assert!(!alone.load(Ordering::Acquire));
	let (_, successor_alone) = new_shards[0].handoff().unwrap();
	assert!(!successor_alone.load(Ordering::Acquire));
	assert_eq!(
		new_shards,
		(COUNT..COUNT * 2)
			.map(|index| Shard {
				index,
				count: COUNT * 2,
				alone: Some(Arc::default()),
			})
			.collect::<Vec<_>>(),
		"the successor serves the generation its predecessor left free"
	);
	let invented_id: [u8; CID_LEN] = rand::random();
	for (form, packet) in invented(invented_id) {
		send(&packet, addr);
		assert!(
			receiver(&old_sockets).is_some(),
			"a {form} skipped the serving generation"
		);
	}

	new.steer(Steer::Beside).unwrap();
	for (generation, sockets, shards) in [(0, &old_sockets, &old_shards), (1, &new_sockets, &new_shards)] {
		for (index, shard) in shards.iter().enumerate() {
			for (form, packet) in chosen(cid(shard)) {
				send(&packet, addr);
				assert_eq!(
					receiver(sockets),
					Some(index),
					"a {form} for generation {generation} member {index} left its member"
				);
			}
		}
	}
	for _ in 0..16 {
		let id: [u8; CID_LEN] = rand::random();
		for (form, packet) in invented(id) {
			send(&packet, addr);
			let first = receiver(&new_sockets);
			assert!(first.is_some(), "a new {form} reached the predecessor");
			// A retransmission repeats the ID it invented, so it reaches the same member.
			send(&packet, addr);
			assert_eq!(receiver(&new_sockets), first, "a retransmitted {form} changed members");
		}
	}

	// The predecessor exits. Its sockets stay open in the successor, so nothing
	// renumbers, and once alone the successor takes its stale packets too, steered
	// through a handle of its own as a process does once its workers own the group.
	drop(old_sockets);
	drop(old);
	new.steering().unwrap().steer(Steer::Alone).unwrap();
	assert!(successor_alone.load(Ordering::Acquire));
	for (index, shard) in new_shards.iter().enumerate() {
		for (form, packet) in chosen(cid(shard)) {
			send(&packet, addr);
			assert_eq!(receiver(&new_sockets), Some(index), "a {form} left member {index}");
		}
		// The predecessor's member at the same position.
		let stale = Shard {
			index: shard.index() - COUNT,
			..shard.clone()
		};
		for (form, packet) in chosen(cid(&stale)) {
			send(&packet, addr);
			assert_eq!(
				receiver(&new_sockets),
				Some(index),
				"a stale {form} for member {index} was not folded onto its position"
			);
		}
	}
}

/// A group bound without room for a successor has none to give, and a
/// handoff that does not describe its sockets is refused.
#[test]
#[cfg(target_os = "linux")]
fn a_handoff_needs_a_second_generation() {
	let group = bind(LOOPBACK, n(2)).unwrap();
	assert_eq!(group.handoff().unwrap_err().kind(), io::ErrorKind::Unsupported);

	let config = room_for_two(LOOPBACK, n(2));
	let group = config.bind().unwrap();
	let mut handoff = group.handoff().unwrap();
	handoff.sockets.pop();
	assert!(matches!(Bound::adopt(handoff), Err(Error::Adopt(_))));

	let mut handoff = group.handoff().unwrap();
	handoff.addr.set_port(handoff.addr.port().wrapping_add(1));
	assert!(matches!(Bound::adopt(handoff), Err(Error::Adopt(_))));

	// Two generations must both fit the byte the filter reads.
	let config = room_for_two(LOOPBACK, n(MAX_SHARDS / 2 + 1));
	assert!(matches!(config.bind(), Err(Error::Count { max: MAX_SHARDS, .. })));
}

/// Datagram protocols that share the port are balanced by flow, even when
/// fields at the QUIC connection-ID offsets change or are missing, and only
/// across the generation taking new handshakes: a member nobody reads would
/// swallow the flow.
#[test]
#[cfg(target_os = "linux")]
fn non_quic_flows_stay_on_one_member() {
	const COUNT: u16 = 4;

	/// Send each protocol's flow to `addr` and require that every packet of it,
	/// truncated or not, lands on one member of `serving`, among `group`.
	fn flows(addr: SocketAddr, group: &[UdpSocket], serving: std::ops::Range<usize>) {
		let flows = [
			("rtp", [0x80, 96, 0, 1, 0, 0, 0, 1, 0x12, 0x34, 0x56, 0x78]),
			// SRT data with KK=0b10 (no encryption); R is toggled below.
			("srt", [0x40, 0, 0, 1, 0x10, 0, 0, 1, 0x12, 0x34, 0x56, 0x78]),
			("stun", [0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4]),
			("dtls", [22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
		];
		let local = SocketAddr::new(addr.ip(), 0);
		for (name, mut packet) in flows {
			// A flow hashed off the generation's first member, so a filter that
			// faults to its first index shows up. Every flow lands in the generation.
			let (sender, owner) = (0..64)
				.find_map(|_| {
					let sender = plain(local);
					sender.send_to(&packet, addr).unwrap();
					let owner = receiver(group).expect("one member receives the flow");
					assert!(
						serving.contains(&owner),
						"{name} reached member {owner}, outside {serving:?}"
					);
					// Whoever answers the flow computes the same member, whichever one asks.
					for index in serving.clone() {
						let shard = Shard {
							index: index as u16,
							count: group.len() as u16,
							alone: Some(Arc::default()),
						};
						let remote = sender.local_addr().unwrap();
						assert_eq!(usize::from(shard.owner(remote).index()), owner, "{name} from {remote}");
					}
					(owner != serving.start).then_some((sender, owner))
				})
				.expect("a flow hashed off the first member");

			for sequence in 2..18u8 {
				packet[3] = sequence;
				if name == "srt" {
					packet[4] ^= 0x04; // retransmission flag
				}
				sender.send_to(&packet, addr).unwrap();
				assert_eq!(receiver(group), Some(owner), "{name} packet {sequence} changed members");
			}

			// Too short to reach the connection-ID offsets the filter reads.
			sender.send_to(&packet[..2], addr).unwrap();
			assert_eq!(
				receiver(group),
				Some(owner),
				"a truncated {name} packet changed members"
			);
		}

		// Flows spread across the generation: 64 flows on one member of four is
		// a 4^-63 chance, not a balance.
		let owners: std::collections::HashSet<_> = (0..64)
			.map(|_| {
				let sender = plain(local);
				sender.send_to(&flows[2].1, addr).unwrap();
				receiver(group).expect("one member receives the flow")
			})
			.collect();
		assert!(owners.len() > 1, "every flow reached one member: {owners:?}");
	}

	for host in [
		IpAddr::from([127, 0, 0, 1]),
		IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
	] {
		let config = room_for_two(SocketAddr::new(host, 0), n(COUNT));
		let old = config.bind().unwrap();
		let addr = old.addr();
		// Every member, the unserved generation included, so a stray lands somewhere seen.
		let group: Vec<UdpSocket> = old
			.handoff()
			.unwrap()
			.sockets
			.into_iter()
			.map(|fd| {
				let socket = UdpSocket::from(fd);
				socket.set_nonblocking(true).unwrap();
				socket
			})
			.collect();

		flows(addr, &group, 0..usize::from(COUNT));

		let new = Bound::adopt(old.handoff().unwrap()).unwrap();
		new.steer(Steer::Beside).unwrap();
		flows(addr, &group, usize::from(COUNT)..usize::from(COUNT) * 2);
	}
}

/// Dropping one serving handle leaves its retained member in the kernel
/// array, so every later slot keeps the position its connection IDs encode.
#[test]
#[cfg(target_os = "linux")]
fn dropping_a_serving_handle_does_not_resize_the_group() {
	let mut group = bind(LOOPBACK, n(2)).unwrap();
	let first = group.member().unwrap().expect("first serving socket");
	let second = group.member().unwrap().expect("second serving socket");
	let shard = second.shard();
	let socket = second.into_inner();
	socket
		.set_read_timeout(Some(std::time::Duration::from_secs(1)))
		.unwrap();
	drop(first);

	let mut packet = [0; CID_LEN + 1];
	packet[0] = 0x40;
	packet[1..].copy_from_slice(&cid(&shard));
	let sender = plain(LOOPBACK);
	sender.send_to(&packet, group.addr()).unwrap();

	let mut buf = [0; 16];
	assert_eq!(socket.recv_from(&mut buf).unwrap().0, packet.len());
}

/// A second group on a held port must lose it while the first is alive, for
/// a named port and a resolved ephemeral one alike: two groups constructing
/// at once would each pass the bind probe before either held the port, then
/// interleave into one group whose filter steers each process's traffic to
/// the other's sockets.
#[test]
#[cfg(target_os = "linux")]
fn a_second_group_cannot_take_the_port() {
	// A port the kernel just handed out and nothing holds any more, which is
	// as close to a reserved port as a test gets.
	let named = {
		let probe = plain(LOOPBACK);
		probe.local_addr().unwrap()
	};

	for addr in [named, LOOPBACK] {
		let first = bind(addr, n(1)).expect("bind the first group");
		let addr = first.addr();

		assert!(
			matches!(bind(addr, n(1)), Err(Error::Overlap { .. })),
			"a second group took a held port"
		);

		// The lock dies with the group, so the port is takeable again.
		drop(first);
		bind(addr, n(1)).expect("the released port must be takeable again");
	}
}

/// Groups binding an ephemeral port at once each get one: no other bind, a
/// group's own included, can take the port between its draw and its first
/// member.
#[test]
#[cfg(target_os = "linux")]
fn concurrent_ephemeral_groups_all_bind() {
	const THREADS: usize = 64;
	const GROUPS: usize = 300;

	std::thread::scope(|scope| {
		let threads: Vec<_> = (0..THREADS)
			.map(|_| {
				scope.spawn(|| {
					for _ in 0..GROUPS {
						bind(LOOPBACK, n(1)).expect("an ephemeral group failed to bind");
					}
				})
			})
			.collect();
		for thread in threads {
			thread.join().unwrap();
		}
	});
}

/// An ephemeral group never lands on a port another holds, even when enough are
/// held that a reuseport bind of port `0` would pick one of them within a thousand tries,
/// few enough to stay under a 1024 descriptor limit.
#[test]
#[cfg(target_os = "linux")]
fn an_ephemeral_group_never_shares_a_held_port() {
	let (_held, ports) = hold([127, 0, 0, 1]);

	for _ in 0..1000 {
		let group = bind(LOOPBACK, n(1)).unwrap();
		assert!(!ports.contains(&group.addr().port()), "joined a held group");
	}
}

/// An ephemeral group binds although another address's groups lock ports the
/// draw could land on: the lock is keyed by port alone, so a draw that lands on
/// one draws again instead of failing with [`Error::Overlap`].
#[test]
#[cfg(target_os = "linux")]
fn an_ephemeral_group_draws_past_another_address_lock() {
	// Locks of its own, so the 200 it holds refuse no other test's named port.
	let dir = std::env::temp_dir().join(format!("kuic-sock-test-{}", std::process::id()));
	std::fs::create_dir_all(&dir).unwrap();
	LOCK_DIR.set(Some(dir.clone()));

	let (held, ports) = hold([127, 0, 0, 2]);

	for _ in 0..1000 {
		let group = bind(LOOPBACK, n(1)).expect("an ephemeral group failed to bind");
		assert!(!ports.contains(&group.addr().port()), "drew a locked port");
	}

	drop(held);
	std::fs::remove_dir_all(dir).unwrap();
}

/// A same-UID reuseport socket already on the address, one the lock cannot
/// see, must fail the first member's bind rather than be joined by it.
#[test]
#[cfg(target_os = "linux")]
fn a_held_address_is_refused_not_joined() {
	let intruder = crate::bind::udp(crate::bind::Udp::new(LOOPBACK).with_reuse_port(true)).unwrap();
	let addr = intruder.local_addr().unwrap();

	let err = bind(addr, n(1)).expect_err("joined the intruder's group");
	assert!(matches!(err, Error::Bind { index: 0, ref source } if source.kind() == io::ErrorKind::AddrInUse));
}

/// The jumps are offsets from the *following* instruction, so an off-by-one
/// silently reads the wrong byte rather than failing to load.
#[test]
#[cfg(target_os = "linux")]
fn the_program_branches_to_the_right_loads() {
	/// Where a jump at `at` lands when taken (`jt`) or not (`jf`).
	fn target(at: usize, offset: u8) -> usize {
		at + 1 + usize::from(offset)
	}

	let program = Program {
		count: 4,
		total: 8,
		base: 4,
		exact: true,
	}
	.insns();
	const HASH: usize = 27;
	assert_eq!(program[1].k, 7, "every load must stay inside the datagram");
	assert_eq!(target(1, program[1].jf), HASH, "a short datagram is hashed as a flow");
	assert_eq!(
		target(3, program[3].jt),
		10,
		"long header must land on the version load"
	);
	assert_eq!(target(3, program[3].jf), 4, "short header must fall through");
	assert_eq!(target(4, program[4].jf), HASH, "no fixed bit is hashed as a flow");
	assert_eq!(program[5].k, 4, "short header reads the fourth CID byte");
	assert_eq!(target(7, program[7].jf), HASH, "no marker is hashed as a flow");
	assert_eq!(program[8].k, 1, "short header reads the shard byte");
	assert_eq!(
		target(9, program[9].k as u8),
		20,
		"short header takes the server reduction"
	);
	assert_eq!(program[10].k, 1, "long header reads its version");
	assert_eq!(target(11, program[11].jt), 16, "v1 checks v1's packet types");
	assert_eq!(target(12, program[12].jt), 13, "v2 checks v2's packet types");
	assert_eq!(target(12, program[12].jf), HASH, "another version is hashed as a flow");
	for (at, handshake) in [(15, 0x30), (18, 0x20)] {
		assert_eq!(program[at].k, handshake, "the Handshake type");
		assert_eq!(target(at, program[at].jt), 19, "a Handshake reads the server's ID");
		assert_eq!(target(at, program[at].jf), 23, "anything else reads the client's ID");
	}
	assert_eq!(program[19].k, 6, "a Handshake reads past version and length");
	assert_eq!(program[23].k, 6, "an Initial reads past version and length");
	assert_eq!(
		(program[20].k, program[21].k),
		(8, 0),
		"beside, a server's ID names its member"
	);
	assert_eq!(
		(program[24].k, program[25].k),
		(4, 4),
		"a client's ID reaches the newest generation"
	);
	assert_eq!(program[HASH].k, libc::SKF_NET_OFF as u32, "a flow reads its IP version");
	assert_eq!(target(29, program[29].jt), 35, "IPv6 reads past its fixed header");
	assert_eq!(target(29, program[29].jf), 30, "IPv4 reads its header length");
	assert_eq!(target(34, program[34].k as u8), 38, "IPv4 joins the flow reduction");
	assert_eq!(
		(program[39].k, program[40].k),
		(4, 4),
		"a flow reaches the newest generation"
	);

	let alone = Program {
		count: 4,
		total: 8,
		base: 4,
		exact: false,
	}
	.insns();
	assert_eq!(
		(alone[20].k, alone[21].k),
		(4, 4),
		"alone, a server's ID folds onto the newest"
	);
}
