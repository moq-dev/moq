//! QUIC-LB forwarding between the servers behind one address.
//!
//! A server whose connection IDs carry a QUIC-LB server ID hands each short-header packet naming
//! another server to that server's forward socket, wrapped with the client's address and the
//! address the packet arrived on. The owner unwraps it and processes it as if the client had sent
//! it there. Replies need nothing more: a connection sends from the address its handshake arrived
//! on, which is the shared one, so only the client-to-server direction takes the extra hop.
//!
//! Long headers are never forwarded: a client picks the destination ID of its handshake, so the
//! handshake relies on the front end keeping a flow on one server. A Handshake packet that strays
//! is dropped, as [`ServerIdGenerator`] refuses an ID naming another server.

use std::{
	collections::{HashMap, HashSet},
	io,
	net::{IpAddr, Ipv6Addr, SocketAddr},
	sync::{Arc, PoisonError, RwLock},
	task::{Context, Poll, ready},
};

use crate::crypto::Sha256;
use kuic_sock::udp::EcnCodepoint;

/// Where a QUIC-LB connection ID carries its server ID: after the byte encoding its length.
pub(crate) const ID_OFFSET: usize = 1;

/// The forward header's version, so a mismatched peer's forwards are dropped rather than misread.
const VERSION: u8 = 0;
/// The truncated HMAC-SHA256 tag that authenticates a forward.
const TAG_LEN: usize = 16;
/// The flag marking a forward that knows the address its packet arrived on.
const ARRIVAL: u8 = 0b100;
/// The header ahead of a forwarded packet: version, flags (ECN and [`ARRIVAL`]), the client's
/// port and IP, the arrival IP, and the tag over all of it and the packet.
pub(crate) const OVERHEAD: usize = 1 + 1 + 2 + 16 + 16 + TAG_LEN;

/// Generates QUIC-LB connection IDs: a byte encoding the length, the server ID, then a random nonce.
pub(crate) struct ServerIdGenerator {
	id: Box<[u8]>,
	nonce_len: usize,
}

impl ServerIdGenerator {
	/// Name `id` in every connection ID, ahead of `nonce_len` random bytes.
	pub(crate) fn new(id: &[u8], nonce_len: usize) -> Self {
		Self {
			id: id.into(),
			nonce_len,
		}
	}
}

impl kuic::CidGenerator for ServerIdGenerator {
	fn generate_cid(&self) -> kuic::ConnectionId {
		use rand::RngExt;
		let cid_len = self.cid_len();
		let mut cid = Vec::with_capacity(cid_len);
		// The "self-encoded length" of server ID and nonce, which puts the server ID at `ID_OFFSET`.
		cid.push((cid_len - 1) as u8);
		cid.extend(self.id.iter());
		cid.extend(rand::rng().random_iter::<u8>().take(self.nonce_len));
		kuic::ConnectionId::new(cid.as_slice())
	}

	/// Only this server's connection IDs: servers sharing a reset secret could otherwise reset each
	/// other's connections, whose packets a client's new flow or an attacker can bring here.
	fn validate(&self, cid: kuic::ConnectionId) -> bool {
		cid.len() == self.cid_len() && usize::from(cid[0]) == cid.len() - 1 && cid[ID_OFFSET..].starts_with(&self.id)
	}

	fn cid_len(&self) -> usize {
		ID_OFFSET + self.id.len() + self.nonce_len
	}

	fn cid_lifetime(&self) -> Option<std::time::Duration> {
		None
	}
}

/// The other servers behind the shared address, by server ID, replaced whole on each update.
#[derive(Clone, Debug, Default)]
pub(crate) struct Peers(Arc<RwLock<Map>>);

/// A snapshot of [`Peers`].
#[derive(Debug, Default)]
pub(crate) struct Map {
	by_id: HashMap<Box<[u8]>, SocketAddr>,
	/// The forward sockets accepted as sources.
	addrs: HashSet<SocketAddr>,
}

impl Map {
	/// Name `id`'s forward socket.
	pub(crate) fn insert(&mut self, id: &[u8], addr: SocketAddr) {
		self.by_id.insert(id.into(), addr);
		self.addrs.insert(addr);
	}

	/// Every peer, by server ID.
	#[cfg(all(test, feature = "toml"))]
	pub(crate) fn peers(&self) -> &HashMap<Box<[u8]>, SocketAddr> {
		&self.by_id
	}
}

impl Peers {
	/// Replace every peer at once.
	pub(crate) fn set(&self, map: Map) {
		*self.0.write().unwrap_or_else(PoisonError::into_inner) = map;
	}

	fn get(&self, id: &[u8]) -> Option<SocketAddr> {
		self.0
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.by_id
			.get(id)
			.copied()
	}

	fn contains(&self, addr: &SocketAddr) -> bool {
		self.0
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.addrs
			.contains(addr)
	}
}

/// A forwarded packet, as the client sent it.
pub(crate) struct Unwrapped<'a> {
	pub remote: SocketAddr,
	pub local_ip: Option<IpAddr>,
	pub ecn: Option<EcnCodepoint>,
	pub packet: &'a [u8],
}

/// One server's forwarding: its server ID, its peers, and the socket forwards travel on.
pub(crate) struct Forward {
	socket: tokio::net::UdpSocket,
	/// The same socket, sending without waiting on the reactor to report it writable, which a
	/// fresh socket is not yet.
	send: std::net::UdpSocket,
	id: Box<[u8]>,
	peers: Peers,
	key: Key,
	/// Scratch for one forward, sent or received.
	buf: Box<[u8]>,
}

impl std::fmt::Debug for Forward {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Forward")
			.field("socket", &self.socket)
			.field("id", &self.id)
			.field("peers", &self.peers)
			.finish_non_exhaustive()
	}
}

impl Forward {
	/// Forward on `socket` between the servers in `peers`, this one named `id` in its connection IDs.
	///
	/// `max_udp_payload_size` bounds the packets a client sends, so a forward never exceeds it
	/// plus [`OVERHEAD`]. The socket may fragment: a full-size packet plus the header can exceed
	/// the path between servers, which carries it anyway.
	pub(crate) fn new(
		socket: std::net::UdpSocket,
		id: &[u8],
		peers: Peers,
		key: Key,
		max_udp_payload_size: u16,
	) -> io::Result<Self> {
		socket.set_nonblocking(true)?;
		let send = socket.try_clone()?;
		let socket = crate::runtime::udp_socket(socket)?;
		Ok(Self {
			socket,
			send,
			id: id.into(),
			peers,
			key,
			buf: vec![0; usize::from(max_udp_payload_size) + OVERHEAD].into(),
		})
	}

	/// Forward `packet` if its connection ID names another server, returning whether it was taken.
	///
	/// A packet naming a server missing from the peers is taken and dropped: answering it here
	/// would reset a connection another server owns. One that `is_local_reset` recognizes stays,
	/// since a stateless reset's connection ID is random and may seem to name another server.
	pub(crate) fn route(
		&mut self,
		packet: &[u8],
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		is_local_reset: impl FnOnce() -> bool,
	) -> bool {
		let Some(id) = self.foreign(packet) else {
			return false;
		};
		if is_local_reset() {
			return false;
		}
		let Some(peer) = self.peers.get(id) else {
			tracing::trace!(id = %hex::encode(id), "dropping a packet for an unknown server");
			return true;
		};
		// A client never sends more than the advertised payload size, so a longer datagram is
		// not a packet for one of our connections.
		let Some(len) = self.seal(packet, remote, local_ip, ecn) else {
			return true;
		};
		match self.send.send_to(&self.buf[..len], peer) {
			Ok(_) => {}
			// Lost like any datagram on a full socket; the client retransmits.
			Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
			Err(err) => tracing::debug!(%err, %peer, "failed to forward a packet"),
		}
		true
	}

	/// Wrap `packet` into the scratch buffer, returning the forward's length, unless it would not fit.
	fn seal(
		&mut self,
		packet: &[u8],
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
	) -> Option<usize> {
		let buf = self.buf.get_mut(..OVERHEAD + packet.len())?;
		buf[0] = VERSION;
		buf[1] = ecn.map_or(0, |ecn| ecn as u8) | local_ip.map_or(0, |_| ARRIVAL);
		buf[2..4].copy_from_slice(&remote.port().to_be_bytes());
		buf[4..20].copy_from_slice(&ipv6(remote.ip()).octets());
		buf[20..36].copy_from_slice(&local_ip.map_or(Ipv6Addr::UNSPECIFIED, ipv6).octets());
		buf[OVERHEAD..].copy_from_slice(packet);
		let tag = self.key.tag(buf);
		buf[OVERHEAD - TAG_LEN..OVERHEAD].copy_from_slice(&tag.as_ref()[..TAG_LEN]);
		Some(buf.len())
	}

	/// Receive the next authentic forward, or `None` for a datagram that is not one.
	pub(crate) fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Unwrapped<'_>>>> {
		let mut read = tokio::io::ReadBuf::new(&mut self.buf);
		let from = ready!(self.socket.poll_recv_from(cx, &mut read))?;
		let len = read.filled().len();
		Poll::Ready(Ok(self.open(from, len)))
	}

	/// Authenticate the forward in the first `len` bytes of the scratch buffer.
	fn open(&mut self, from: SocketAddr, len: usize) -> Option<Unwrapped<'_>> {
		// Checked before the tag, so a stranger costs a lookup and never a hash.
		if !self.peers.contains(&from) {
			return None;
		}
		let buf = &self.buf[..len];
		if len < OVERHEAD || buf[0] != VERSION {
			return None;
		}
		let expected = self.key.tag(buf);
		rind::constant_time::verify(&expected.as_ref()[..TAG_LEN], &buf[OVERHEAD - TAG_LEN..OVERHEAD]).ok()?;

		let packet = &buf[OVERHEAD..];
		// Never forward again, and never answer for a connection another server owns: a peer
		// with a stale view of who owns an ID would otherwise loop or reset it.
		if self.foreign(packet).is_some() || packet.first().is_none_or(|first| first & 0x80 != 0) {
			return None;
		}

		let flags = buf[1];
		let port = u16::from_be_bytes([buf[2], buf[3]]);
		let ip = |at: usize| canonical(Ipv6Addr::from(<[u8; 16]>::try_from(&buf[at..at + 16]).unwrap()));
		Some(Unwrapped {
			remote: SocketAddr::new(ip(4), port),
			local_ip: (flags & ARRIVAL != 0).then(|| ip(20)),
			ecn: EcnCodepoint::from_bits(flags),
			packet,
		})
	}

	/// The server ID in `packet`'s connection ID, when it is a short header naming another server.
	fn foreign<'a>(&self, packet: &'a [u8]) -> Option<&'a [u8]> {
		if packet.first()? & 0x80 != 0 {
			return None;
		}
		let start = 1 + ID_OFFSET;
		let id = packet.get(start..start + self.id.len())?;
		(id != &*self.id).then_some(id)
	}
}

/// `key` on the process's provider.
#[cfg(test)]
pub(crate) fn test_key(key: &[u8; 32]) -> Key {
	Key::new(crate::crypto::sha(&crate::crypto::provider()).unwrap(), key)
}

/// The key that authenticates forwards between servers, on the crypto provider's HMAC-SHA256.
pub(crate) struct Key {
	sha: Sha256,
	key: [u8; 32],
	/// The authenticated bytes, gathered for the provider's one-message HMAC.
	scratch: Vec<u8>,
}

impl Key {
	pub(crate) fn new(sha: Sha256, key: &[u8; 32]) -> Self {
		Self {
			sha,
			key: *key,
			scratch: Vec::new(),
		}
	}

	/// The MAC over `forward`'s header, short of the tag itself, and its packet.
	fn tag(&mut self, forward: &[u8]) -> [u8; 32] {
		self.scratch.clear();
		self.scratch.extend_from_slice(&forward[..OVERHEAD - TAG_LEN]);
		self.scratch.extend_from_slice(&forward[OVERHEAD..]);
		self.sha.hmac(&self.key, &self.scratch)
	}
}

fn ipv6(ip: IpAddr) -> Ipv6Addr {
	match ip {
		IpAddr::V4(ip) => ip.to_ipv6_mapped(),
		IpAddr::V6(ip) => ip,
	}
}

fn canonical(ip: Ipv6Addr) -> IpAddr {
	match ip.to_ipv4_mapped() {
		Some(ip) => IpAddr::V4(ip),
		None => IpAddr::V6(ip),
	}
}

#[cfg(test)]
mod tests {
	use std::{future::poll_fn, net::Ipv4Addr};

	use super::*;

	const KEY: [u8; 32] = [7; 32];

	type Opened = (SocketAddr, Option<IpAddr>, Option<EcnCodepoint>, Vec<u8>);

	fn socket() -> std::net::UdpSocket {
		std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
	}

	/// A forward tag on the provider matches the one rind computed, so servers on either side
	/// of an upgrade still authenticate each other's forwards.
	#[test]
	fn tag_matches_rind() {
		use rind::hmac;

		let forward: Vec<u8> = (0..OVERHEAD as u8 + 40).collect();
		let mut mac = hmac::Context::with_key(&hmac::Key::new(&hmac::HMAC_SHA256, &KEY));
		mac.update(&forward[..OVERHEAD - TAG_LEN]);
		mac.update(&forward[OVERHEAD..]);
		// A forward's tag skips its own bytes, between the header and the packet.
		assert_eq!(test_key(&KEY).tag(&forward), mac.sign().as_ref());
	}

	/// A server vouches for the connection IDs it issues, whichever of its runs did, and for no
	/// others, so it never resets another server's connection.
	#[test]
	fn a_server_validates_only_its_own_ids() {
		use kuic::CidGenerator as _;

		let own = ServerIdGenerator::new(&[1, 2], 4);
		let issued = |id: &[u8], nonce_len| ServerIdGenerator::new(id, nonce_len).generate_cid();
		assert!(own.validate(issued(&[1, 2], 4)));
		assert!(!own.validate(issued(&[1, 3], 4)));
		assert!(!own.validate(issued(&[1, 2], 5)));
		assert!(!own.validate(kuic::ConnectionId::new(&[7, 1, 2, 0, 0, 0, 0])));
		assert!(!own.validate(kuic::ConnectionId::new(&[])));
	}

	/// A long header stays here even when the following short header names a different server.
	#[test]
	fn a_short_header_after_zero_rtt_still_needs_our_server_id() {
		use kuic::CidGenerator as _;
		use kuic::endpoint::{Config, DatagramEvent, Endpoint, Received};

		let own = Arc::new(ServerIdGenerator::new(&[1], 4));
		let mut config = Config::default();
		config.cid_generator = Some(own.clone());
		let mut endpoint = Endpoint::new(config, false).unwrap();
		let mut answer = |server| {
			// QUIC v1 0-RTT, our DCID, empty SCID and 32 bytes of ignored payload.
			let mut data = vec![0xd0, 0, 0, 0, 1, own.cid_len() as u8];
			data.extend_from_slice(&own.generate_cid());
			data.extend([0, 32]);
			data.extend([0; 32]);
			data.extend(short(server));
			data.extend([0; 32]);
			let received = Received {
				remote: (Ipv4Addr::LOCALHOST, 443).into(),
				local_ip: None,
				ecn: None,
				arrival: None,
				data: data.as_slice().into(),
			};
			endpoint.handle(kio::clock::Instant::ZERO, received, &mut Vec::new())
		};
		assert!(answer(2).is_none());
		assert!(matches!(answer(1), Some(DatagramEvent::Response(_))));
	}

	/// The server named `id`, forwarding on `socket` under `key`.
	fn server(id: u8, socket: std::net::UdpSocket, peers: &Peers, key: &[u8; 32]) -> Forward {
		Forward::new(socket, &[id], peers.clone(), test_key(key), 1200).unwrap()
	}

	/// A short header whose connection ID names server `id`.
	fn short(id: u8) -> Vec<u8> {
		vec![0x40, 5, id, 0xa, 0xb, 0xc, 0xd, 0x01, 0x02]
	}

	/// The next datagram `forward` receives, opened.
	async fn recv(forward: &mut Forward) -> Option<Opened> {
		let next = poll_fn(|cx| {
			forward
				.poll_recv(cx)
				.map_ok(|opened| opened.map(|o| (o.remote, o.local_ip, o.ecn, o.packet.to_vec())))
		});
		kio::clock::timeout(std::time::Duration::from_secs(5), next)
			.await
			.expect("a datagram")
			.unwrap()
	}

	/// Servers 1 and 2, each listing both.
	fn pair() -> (Forward, Forward, Peers) {
		let (a, b) = (socket(), socket());
		let peers = Peers::default();
		let mut map = Map::default();
		map.insert(&[1], a.local_addr().unwrap());
		map.insert(&[2], b.local_addr().unwrap());
		peers.set(map);
		(server(1, a, &peers, &KEY), server(2, b, &peers, &KEY), peers)
	}

	#[tokio::test]
	async fn a_forward_arrives_as_the_client_sent_it() {
		let (mut a, mut b, _) = pair();
		let client: SocketAddr = "192.0.2.7:5000".parse().unwrap();
		let arrival: IpAddr = "198.51.100.1".parse().unwrap();

		assert!(a.route(&short(2), client, Some(arrival), Some(EcnCodepoint::Ce), || false));
		assert_eq!(
			recv(&mut b).await,
			Some((client, Some(arrival), Some(EcnCodepoint::Ce), short(2)))
		);

		// An IPv6 client, through a server that never learned the arrival address.
		let client: SocketAddr = "[2001:db8::7]:5000".parse().unwrap();
		assert!(a.route(&short(2), client, None, None, || false));
		assert_eq!(recv(&mut b).await, Some((client, None, None, short(2))));
	}

	/// What stays: this server's own connection IDs, long headers, anything too short to carry a
	/// server ID, and a stateless reset for one of this server's connections, whose random
	/// connection ID may seem to name another. A short header for a server nobody listed is taken
	/// and dropped.
	#[tokio::test]
	async fn only_another_servers_short_headers_leave() {
		let (mut a, _b, _) = pair();
		let client: SocketAddr = "192.0.2.7:5000".parse().unwrap();
		assert!(!a.route(&short(1), client, None, None, || false));
		let mut long = short(2);
		long[0] = 0xc0;
		assert!(!a.route(&long, client, None, None, || false));
		assert!(!a.route(&[0x40, 5], client, None, None, || false));
		assert!(a.route(&short(3), client, None, None, || false));
		assert!(!a.route(&short(2), client, None, None, || true));
	}

	/// A forward opens only from a listed peer, under the shared key, and only for this server: a
	/// peer with a stale map must not make it forward again or answer for another server.
	#[tokio::test]
	async fn a_forward_needs_a_peer_the_key_and_this_server() {
		let (mut a, mut b, peers) = pair();
		let client: SocketAddr = "192.0.2.7:5000".parse().unwrap();
		let b_addr = b.socket.local_addr().unwrap();

		// Not listed, with the right key.
		let mut stranger = server(1, socket(), &peers, &KEY);
		assert!(stranger.route(&short(2), client, None, None, || false));
		assert_eq!(recv(&mut b).await, None);

		// Listed, with the wrong key.
		let mut forged = server(3, socket(), &peers, &[8; 32]);
		let mut map = Map::default();
		map.insert(&[1], a.socket.local_addr().unwrap());
		map.insert(&[2], b_addr);
		map.insert(&[3], forged.socket.local_addr().unwrap());
		peers.set(map);
		assert!(forged.route(&short(2), client, None, None, || false));
		assert_eq!(recv(&mut b).await, None);

		// Server 1 sending server 2 a packet of its own, as a stale map would.
		let len = a.seal(&short(1), client, None, None).unwrap();
		a.send.send_to(&a.buf[..len], b_addr).unwrap();
		assert_eq!(recv(&mut b).await, None);

		// Still open to a real forward.
		assert!(a.route(&short(2), client, None, None, || false));
		assert!(recv(&mut b).await.is_some());
	}
}
