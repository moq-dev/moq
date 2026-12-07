//! Single-UDP-port media mux for the WHIP/WHEP servers.
//!
//! str0m is sans-IO, so each [`Session`](crate::session::Session) needs UDP
//! datagrams fed to it. The naive approach (one ephemeral socket per session)
//! makes the media port unpredictable, so a deployment behind a firewall would
//! have to open the whole ephemeral range. Instead every server session shares
//! **one** UDP socket bound to a configured port; a demux task reads that socket
//! and routes each datagram to the right session.
//!
//! Routing key: ICE. A session is registered under the local ICE ufrag we mint
//! for it ([`IceCreds::new`]). The peer's first packets are STUN binding
//! requests whose USERNAME is `<our-ufrag>:<their-ufrag>`, so we parse the local
//! ufrag out of the STUN message and look the session up. A binding request
//! signed with that session's password caches `addr -> session`, so subsequent
//! DTLS/RTP/RTCP (which carry no ufrag) route by address.
//!
//! A binding request always routes by its ufrag, but one for an address another
//! live session holds only claims it: anyone holding a session can sign a request,
//! and a spoofed source proves nothing. The claim takes the address once the
//! claimant's own ICE connects, if the address answered one of the claimant's checks
//! ([`Route::confirm`]), which proves its peer is there since only that address saw the
//! check (STUN responses go to both sessions meanwhile), or once the holder ends. So
//! a peer that re-offers from the same address reaches its new session, and neither
//! a forged request nor a session answering its own check from a spoofed source
//! moves anyone's traffic.
//!
//! Backpressure mirrors a UDP socket buffer: each session has a bounded inbox
//! and a full inbox drops the datagram (WebRTC tolerates loss). A closed inbox
//! (session ended) evicts the address-cache entry; the [`Registration`] guard the
//! accept path holds for the session's lifetime removes the rest.
//!
//! A session holds or claims at most [`MAX_ADDRS`] addresses, least recently signed
//! first out, so a peer signing requests from rotating spoofed sources grows only its
//! own short list, and a session's end removes its entries without a sweep.
//!
//! The socket is either bound by the mux, or a port shared with other stacks that
//! feeds the mux the WebRTC media path ([`Feed`]), such as a QUIC listener's
//! [`moq_tokio::quic::demux::WebRtc`]. A feed that ends closes every session and
//! refuses new ones, since nothing will reach them again.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use crate::ice::{Inbound, Packet, Pin, Transmit};
use bytes::Bytes;
use moq_tokio::quic::demux::WebRtc;
use str0m::ice::{IceCreds, StunMessage};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::Result;
use crate::session::advertised_candidates;

/// The most addresses one session holds or claims at once. A peer has a handful of
/// candidates (host per interface, reflexive, relayed), and its consent checks keep
/// the address in use the most recent.
const MAX_ADDRS: usize = 16;

/// Per-session routing table, shared between the demux task and the accept path.
struct Registry {
	/// Checks a binding request's MESSAGE-INTEGRITY, as str0m does.
	hmac: &'static dyn str0m::crypto::Sha1HmacProvider,
	/// Local ICE ufrag -> session. Populated at registration, the only
	/// way a brand-new peer (STUN binding request) finds its session.
	by_ufrag: HashMap<String, Session>,
	/// Source address -> session inbox. Cached after first contact so non-STUN
	/// packets (DTLS/RTP/RTCP, which carry no ufrag) route without parsing.
	by_addr: HashMap<SocketAddr, Arc<Entry>>,
	/// Source address -> the session a signed binding request claimed it for while
	/// another session holds it, until [`Route::confirm`] or the holder's end.
	claims: HashMap<SocketAddr, Arc<Entry>>,
	/// The feed ended: every session was dropped, and no new one registers.
	closed: bool,
}

/// A registered session and the addresses it holds or claims.
struct Session {
	entry: Arc<Entry>,
	/// Every key in `by_addr` or `claims` naming `entry`, least recently signed first.
	addrs: VecDeque<SocketAddr>,
}

struct Entry {
	ufrag: String,
	/// The session's ICE password, which only its peer can sign a binding request with.
	pass: String,
	sender: mpsc::Sender<Packet>,
}

/// The shared media socket plus its demux routing table.
///
/// One per [`Server`](crate::server::Server), bound or fed when the server is.
pub(crate) struct Mux {
	/// Sends from the shared socket.
	transmit: Arc<dyn Transmit>,
	/// The address the shared socket is bound to.
	local: SocketAddr,
	registry: Arc<Mutex<Registry>>,
	/// ICE host candidates to advertise: the configured addresses (or the
	/// bound address if none).
	candidates: Vec<SocketAddr>,
	/// The feed a fed mux reads, whose listening socket can go away and come back.
	feed: Option<Arc<dyn Feed>>,
	/// The task reading the socket or feed, which holds it open until aborted.
	demux: tokio::task::JoinHandle<()>,
}

impl Drop for Mux {
	fn drop(&mut self) {
		// Release the port once the server and every session it accepted are gone.
		self.demux.abort();
	}
}

/// Removes a session's ufrag entry and every address it holds or claims when
/// dropped. The accept path hands this to the session task, so the registration
/// lives exactly as long as the session.
pub(crate) struct Registration {
	ufrag: String,
	registry: Arc<Mutex<Registry>>,
}

impl Drop for Registration {
	fn drop(&mut self) {
		let mut registry = self.registry.lock().unwrap();
		let Some(session) = registry.by_ufrag.remove(&self.ufrag) else {
			return;
		};
		for addr in session.addrs {
			registry.release(&session.entry, addr);
		}
	}
}

/// A session's handle on its routing, which it confirms an address on.
pub(crate) struct Route {
	ufrag: String,
	registry: Arc<Mutex<Registry>>,
}

impl Route {
	/// Take `src` if this session claimed it: its ICE connected, and `src` answered a check
	/// the session sent there, which proves its peer is at `src` (see `ice::agent::answers_check`).
	pub(crate) fn confirm(&self, src: SocketAddr) {
		let mut registry = self.registry.lock().unwrap();
		if registry.claims.get(&src).is_some_and(|claim| claim.ufrag == self.ufrag) {
			let claim = registry.claims.remove(&src).expect("the claim was found");
			if let Some(holder) = registry.by_addr.insert(src, claim) {
				registry.forget(&holder.ufrag, src);
			}
		}
	}
}

impl Registry {
	fn new() -> Self {
		Self {
			hmac: rind_str0m::default_provider().sha1_hmac_provider,
			by_ufrag: HashMap::new(),
			by_addr: HashMap::new(),
			claims: HashMap::new(),
			closed: false,
		}
	}

	/// Deliver a datagram from `src`, in [`crate::ice::canonical`] form, to its sessions.
	fn dispatch(&mut self, src: SocketAddr, data: &[u8]) {
		for entry in self.route(src, &Datagram::parse(data)).into_iter().flatten() {
			// Bounded like a socket buffer: drop on full, as WebRTC tolerates loss. A closed
			// inbox is evicted on its address's next route.
			let _ = entry.sender.try_send((data.to_vec(), src));
		}
	}

	/// Drop every session, ending each one's inbound, and refuse new ones.
	fn close(&mut self) {
		self.closed = true;
		self.by_ufrag.clear();
		self.by_addr.clear();
		self.claims.clear();
	}

	/// The sessions a datagram from `src` goes to.
	///
	/// A binding request goes to the session it names. Signed with that session's password,
	/// it takes `src` if no live session holds it, or else claims it. A forged one moves
	/// nothing, and the named session drops it. A STUN answer goes to both the holder and
	/// the claimant, since either may have sent the check; anything else to the holder.
	fn route(&mut self, src: SocketAddr, datagram: &Datagram) -> [Option<Arc<Entry>>; 2] {
		match datagram {
			Datagram::Request(request) => {
				let named = (request.split_username())
					.and_then(|(local, _remote)| self.by_ufrag.get(local))
					.map(|session| session.entry.clone());
				let Some(entry) = named else {
					return [self.holder(src), None];
				};
				let hmac = self.hmac;
				if request.verify(entry.pass.as_bytes(), |key, payloads| hmac.sha1_hmac(key, payloads)) {
					match self.holder(src) {
						None => {
							self.by_addr.insert(src, entry.clone());
						}
						// The holder refreshing its own address leaves any claim on it, which
						// waits for its claimant to confirm, end, or be replaced.
						Some(holder) if Arc::ptr_eq(&holder, &entry) => {}
						Some(_) => {
							if let Some(replaced) = self.claims.insert(src, entry.clone())
								&& !Arc::ptr_eq(&replaced, &entry)
							{
								self.forget(&replaced.ufrag, src);
							}
						}
					}
					self.touch(&entry, src);
				}
				[Some(entry), None]
			}
			Datagram::Answer => [self.holder(src), self.claims.get(&src).cloned()],
			Datagram::Other => [self.holder(src), None],
		}
	}

	/// Record that `entry` holds or claims `src`, most recently, evicting its least
	/// recently signed address past [`MAX_ADDRS`].
	fn touch(&mut self, entry: &Arc<Entry>, src: SocketAddr) {
		let Some(session) = self.by_ufrag.get_mut(&entry.ufrag) else {
			return;
		};
		session.addrs.retain(|addr| *addr != src);
		session.addrs.push_back(src);
		if session.addrs.len() > MAX_ADDRS {
			let oldest = session.addrs.pop_front().expect("over the limit");
			self.release(entry, oldest);
		}
	}

	/// Drop `addr` from the session `ufrag`'s list, once another session took it.
	fn forget(&mut self, ufrag: &str, addr: SocketAddr) {
		if let Some(session) = self.by_ufrag.get_mut(ufrag) {
			session.addrs.retain(|held| *held != addr);
		}
	}

	/// Remove `entry`'s hold or claim on `addr`, leaving any other session's.
	fn release(&mut self, entry: &Arc<Entry>, addr: SocketAddr) {
		if self.by_addr.get(&addr).is_some_and(|held| Arc::ptr_eq(held, entry)) {
			self.by_addr.remove(&addr);
		}
		if self.claims.get(&addr).is_some_and(|claim| Arc::ptr_eq(claim, entry)) {
			self.claims.remove(&addr);
		}
	}

	/// The live session holding `src`: its holder, or once that ends, its claimant.
	fn holder(&mut self, src: SocketAddr) -> Option<Arc<Entry>> {
		if let Some(entry) = self.by_addr.get(&src)
			&& !entry.sender.is_closed()
		{
			return Some(entry.clone());
		}
		self.by_addr.remove(&src);
		let claim = self.claims.remove(&src).filter(|claim| !claim.sender.is_closed())?;
		self.by_addr.insert(src, claim.clone());
		Some(claim)
	}
}

/// What a datagram is, as far as routing it goes.
enum Datagram<'a> {
	/// A STUN binding request, which names its session.
	Request(Box<StunMessage<'a>>),
	/// Any other STUN message, such as the answer to a check.
	Answer,
	/// DTLS, RTP, or RTCP, which carries no session.
	Other,
}

impl<'a> Datagram<'a> {
	fn parse(data: &'a [u8]) -> Self {
		// Only STUN starts with 0..=3 (RFC 7983), so media skips the parse.
		if data.first().is_none_or(|first| *first > 3) {
			return Self::Other;
		}
		match StunMessage::parse(data) {
			Ok(message) if message.is_binding_request() => Self::Request(Box::new(message)),
			_ => Self::Answer,
		}
	}
}

impl Mux {
	/// Bind the shared socket to `udp_bind` and spawn the demux task. The
	/// advertised candidates are `ice_candidates` as given (a port of 0 taking
	/// the bound port), or the bound address when none are configured. An
	/// unspecified bind falls back to loopback for local testing.
	pub(crate) async fn bind(udp_bind: SocketAddr, ice_candidates: &[SocketAddr]) -> Result<Self> {
		let socket = Arc::new(UdpSocket::bind(udp_bind).await?);
		let local = socket.local_addr()?;
		let candidates = advertised_candidates(ice_candidates, local)?;
		let transmit = crate::ice::udp(socket.clone())?;
		let registry = Arc::new(Mutex::new(Registry::new()));
		let demux = tokio::spawn(read(socket, registry.clone()));

		tracing::info!(?candidates, bound = %local, "webrtc media mux listening");
		Ok(Self {
			transmit,
			local,
			registry,
			candidates,
			feed: None,
			demux,
		})
	}

	/// Serve the WebRTC media path a listener on a shared port diverts to `webrtc`,
	/// answering through that port. Candidates are chosen as [`Self::bind`] does, against
	/// the port's address.
	pub(crate) fn feed(webrtc: WebRtc, ice_candidates: &[SocketAddr]) -> Result<Self> {
		let local = webrtc
			.local_addr()
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the webrtc feed has no listening socket"))?;
		// ICE on a real socket races the network on the host clock.
		kio::clock::host_time();
		Self::fed(Arc::new(webrtc), local, ice_candidates)
	}

	/// Serve the datagrams `feed` delivers, sending through it, on a port bound at `local`.
	fn fed<F: Feed + 'static>(feed: Arc<F>, local: SocketAddr, ice_candidates: &[SocketAddr]) -> Result<Self> {
		let candidates = advertised_candidates(ice_candidates, local)?;
		let registry = Arc::new(Mutex::new(Registry::new()));
		let demux = tokio::spawn(follow(feed.clone(), registry.clone()));

		tracing::info!(?candidates, shared = %local, "webrtc media mux fed from a shared port");
		Ok(Self {
			transmit: feed.clone(),
			local,
			registry,
			candidates,
			feed: Some(feed),
			demux,
		})
	}

	/// The address the shared socket is bound to.
	pub(crate) fn local_addr(&self) -> SocketAddr {
		self.local
	}

	/// Mint ICE credentials for a new session and register its inbox. Returns
	/// the credentials (set on the session's [`Rtc`](str0m::Rtc) so the demux's
	/// ufrag lookup matches), the inbox receiver the session reads from, and a
	/// [`Registration`] guard the session task must hold for its lifetime. Fails
	/// once the feed ended, or while it has no listening socket on the address the
	/// mux advertises, since ICE could not reach the port the answer names.
	pub(crate) fn register(&self) -> Result<(IceCreds, Inbound, Registration)> {
		if self
			.feed
			.as_ref()
			.is_some_and(|feed| feed.local_addr() != Some(self.local))
		{
			return Err(io::Error::new(
				io::ErrorKind::NotConnected,
				"the webrtc feed has no listening socket on its advertised address",
			)
			.into());
		}
		let creds = IceCreds::new();
		let (tx, rx) = mpsc::channel(crate::ice::INBOX);
		let entry = Arc::new(Entry {
			ufrag: creds.ufrag.clone(),
			pass: creds.pass.clone(),
			sender: tx,
		});
		let session = Session {
			entry,
			addrs: VecDeque::new(),
		};
		let mut registry = self.registry.lock().unwrap();
		if registry.closed {
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the webrtc feed ended").into());
		}
		registry.by_ufrag.insert(creds.ufrag.clone(), session);
		drop(registry);
		let registration = Registration {
			ufrag: creds.ufrag.clone(),
			registry: self.registry.clone(),
		};
		let route = Route {
			ufrag: creds.ufrag.clone(),
			registry: self.registry.clone(),
		};
		let inbound = Inbound {
			packets: rx,
			route: Some(route),
		};
		Ok((creds, inbound, registration))
	}

	/// Sends from the shared socket, handed to each session.
	pub(crate) fn transmit(&self) -> Arc<dyn Transmit> {
		self.transmit.clone()
	}

	/// ICE host candidates to advertise in the SDP answer. The session tags each
	/// inbound datagram with the family-matching candidate; never empty (falls
	/// back to the bound address or loopback).
	pub(crate) fn candidates(&self) -> &[SocketAddr] {
		&self.candidates
	}
}

/// A port shared with other stacks, which delivers the WebRTC media path and sends
/// replies from the same port.
trait Feed: Transmit {
	/// The next datagram and its source, in [`crate::ice::canonical`] form, or `None`
	/// once nothing more will arrive.
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<(Bytes, SocketAddr)>>;

	/// The address of the listening socket attached now, if any.
	fn local_addr(&self) -> Option<SocketAddr>;
}

impl Feed for WebRtc {
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<(Bytes, SocketAddr)>> {
		WebRtc::poll_recv(self, waiter).map(|datagram| datagram.map(|datagram| (datagram.data, datagram.remote)))
	}

	fn local_addr(&self) -> Option<SocketAddr> {
		WebRtc::local_addr(self)
	}
}

/// A datagram for the feed to send. The feed maps an IPv4 destination for an AF_INET6
/// socket itself, and the kernel picks the source address, as it does for a bound mux.
fn transmit(data: &[u8], dst: SocketAddr) -> moq_tokio::quic::demux::Transmit<'_> {
	moq_tokio::quic::demux::Transmit {
		destination: dst,
		ecn: None,
		contents: data,
		segment_size: None,
		src_ip: None,
	}
}

// The listener's socket wakes every sender blocked on it, so any number may wait.
impl Transmit for WebRtc {
	fn try_send(&self, data: &[u8], dst: SocketAddr) -> io::Result<bool> {
		match WebRtc::poll_send(self, &kio::Waiter::noop(), &transmit(data, dst)) {
			Poll::Ready(result) => result.map(|()| true),
			Poll::Pending => Ok(false),
		}
	}

	fn send<'a>(&'a self, data: &'a [u8], dst: SocketAddr) -> crate::ice::Sending<'a> {
		Box::pin(kio::wait(move |waiter| {
			WebRtc::poll_send(self, waiter, &transmit(data, dst))
		}))
	}

	fn pin(&self, remote: SocketAddr) -> Option<Pin> {
		Some(Box::new(WebRtc::pin(self, remote)))
	}
}

/// Read the shared socket forever, routing each datagram to its session.
async fn read(socket: Arc<UdpSocket>, registry: Arc<Mutex<Registry>>) {
	let mut buf = vec![0u8; 65_535];
	loop {
		let (len, src) = match socket.recv_from(&mut buf).await {
			Ok(v) => v,
			// recv errors on UDP are typically transient (e.g. an ICMP
			// port-unreachable surfacing as ECONNREFUSED); keep serving.
			Err(err) => {
				tracing::warn!(%err, "webrtc media mux recv failed");
				continue;
			}
		};
		// A dual-stack bind reports IPv4 peers as `::ffff:a.b.c.d`; unmap before
		// this address becomes a registry key or reaches ICE (see `crate::ice::canonical`).
		let src = crate::ice::canonical(src);
		registry.lock().unwrap().dispatch(src, &buf[..len]);
	}
}

/// Route everything `feed` delivers until it ends, then close every session.
async fn follow<F: Feed>(feed: Arc<F>, registry: Arc<Mutex<Registry>>) {
	// Listeners on other threads can keep the feed ready forever, and tokio's budget cannot
	// see a kio poll, so this yields on its own to let the sessions it feeds run.
	let mut budget = kio::coop::Budget::new(64);
	loop {
		let next = kio::wait(|waiter| {
			std::task::ready!(budget.poll_yield(waiter));
			feed.poll_recv(waiter)
		});
		let Some((data, src)) = next.await else {
			break;
		};
		registry.lock().unwrap().dispatch(src, &data);
	}
	tracing::error!("the webrtc feed ended: its shared port's listener is gone, so every session closes");
	registry.lock().unwrap().close();
}

#[cfg(test)]
mod tests {
	use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
	use std::time::Duration;

	use str0m::ice::{StunMessage, TransId};

	use super::*;

	/// SHA1-HMAC for a STUN MESSAGE-INTEGRITY, matching what str0m signs with.
	fn sha1_hmac(key: &[u8], payloads: &[&[u8]]) -> [u8; 20] {
		use rind::hmac;

		let key = hmac::Key::new(&hmac::legacy::HMAC_SHA1, key);
		let mut ctx = hmac::Context::with_key(&key);
		for payload in payloads {
			ctx.update(payload);
		}
		let mut out = [0u8; 20];
		out.copy_from_slice(ctx.sign().as_ref());
		out
	}

	/// Forge the STUN binding request a peer opens an ICE session with, addressed
	/// to the session holding `creds`. Signed with that session's password, which
	/// is what str0m authenticates an inbound request against.
	fn binding_request(creds: &IceCreds) -> Vec<u8> {
		let username = format!("{}:peer", creds.ufrag);
		let msg = StunMessage::binding_request(&username, TransId::new(), true, 0, 0, false);
		let mut buf = vec![0u8; 1024];
		let len = msg
			.to_bytes(Some(creds.pass.as_bytes()), &mut buf, sha1_hmac)
			.expect("serialize binding request");
		buf.truncate(len);
		buf
	}

	#[tokio::test]
	async fn routes_per_peer_until_unregistered() {
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let (a, mut inbound_a, registration_a) = mux.register().unwrap();
		let (b, mut inbound_b, _registration_b) = mux.register().unwrap();
		let unknown = IceCreds::new();
		let (request_a, request_b, request_unknown) =
			(binding_request(&a), binding_request(&b), binding_request(&unknown));
		fn parse(request: &[u8]) -> Datagram<'_> {
			let datagram = Datagram::parse(request);
			assert!(matches!(datagram, Datagram::Request(_)), "not a binding request");
			datagram
		}
		let address_a = "127.0.0.1:10001".parse().unwrap();
		let address_b = "127.0.0.1:10002".parse().unwrap();
		let mut registry = mux.registry.lock().unwrap();
		assert!(registry.route(address_a, &parse(&request_unknown))[0].is_none());
		registry.route(address_a, &parse(&request_a))[0]
			.clone()
			.unwrap()
			.sender
			.try_send((vec![1], address_a))
			.unwrap();
		// A cached address routes without a ufrag.
		registry.route(address_a, &Datagram::Other)[0]
			.clone()
			.unwrap()
			.sender
			.try_send((vec![2], address_a))
			.unwrap();
		registry.route(address_b, &parse(&request_b))[0]
			.clone()
			.unwrap()
			.sender
			.try_send((vec![3], address_b))
			.unwrap();
		drop(registry);
		assert_eq!(inbound_a.packets.try_recv().unwrap().0, [1]);
		assert_eq!(inbound_a.packets.try_recv().unwrap().0, [2]);
		assert_eq!(inbound_b.packets.try_recv().unwrap().0, [3]);

		// Unregister even while an inbox is still held: cached addresses cannot
		// keep routing traffic after the peer ends.
		drop(registration_a);
		let mut registry = mux.registry.lock().unwrap();
		assert!(registry.route(address_a, &Datagram::Other)[0].is_none());
		assert!(registry.route(address_a, &parse(&request_a))[0].is_none());
	}

	/// A signed binding request for an address another session holds only claims it: the
	/// claimant gets the answers to its checks, and takes the address once its ICE confirms the
	/// path, or the holder ends. A forged request claims nothing.
	#[tokio::test]
	async fn a_claimed_address_moves_once_confirmed() {
		kio::clock::host_time();
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let port = mux.local_addr().port();
		let (old, mut old_inbound, _old_registration) = mux.register().unwrap();
		let (new, mut new_inbound, _new_registration) = mux.register().unwrap();
		let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let send = async |data: &[u8]| peer.send_to(data, (Ipv4Addr::LOCALHOST, port)).await.unwrap();
		let recv = async |inbound: &mut Inbound| {
			kio::clock::timeout(Duration::from_secs(5), inbound.packets.recv())
				.await
				.expect("the demux routes the datagram")
				.expect("session inbox stayed open")
				.0
		};
		const DTLS: &[u8] = &[22, 254, 253];
		const ANSWER: &[u8] = &[1, 1, 0, 0];

		let request = binding_request(&old);
		send(&request).await;
		assert_eq!(recv(&mut old_inbound).await, request);

		// Forged: it reaches the session it names, which drops it, and claims nothing.
		let forged = binding_request(&IceCreds {
			ufrag: new.ufrag.clone(),
			pass: old.pass.clone(),
		});
		send(&forged).await;
		assert_eq!(recv(&mut new_inbound).await, forged);
		send(ANSWER).await;
		assert_eq!(recv(&mut old_inbound).await, ANSWER);

		// Signed: a claim, so the new session gets the answers to its checks, while the old one
		// keeps the address.
		let request = binding_request(&new);
		send(&request).await;
		assert_eq!(recv(&mut new_inbound).await, request);
		send(ANSWER).await;
		assert_eq!(recv(&mut old_inbound).await, ANSWER);
		assert_eq!(recv(&mut new_inbound).await, ANSWER);
		send(DTLS).await;
		assert_eq!(recv(&mut old_inbound).await, DTLS, "a claim moved the address");

		// Confirmed: the address moves.
		let peer_addr = peer.local_addr().unwrap();
		new_inbound.route.as_ref().unwrap().confirm(peer_addr);
		send(DTLS).await;
		assert_eq!(recv(&mut new_inbound).await, DTLS);
		assert!(
			old_inbound.packets.try_recv().is_err(),
			"the old session kept the address"
		);
	}

	/// A session whose peer can send from a victim's address, but receives only at its own,
	/// connects yet never takes the victim's address. Only a peer at that address, as one
	/// re-offering from it is, takes it.
	#[tokio::test]
	async fn only_an_address_that_answered_a_check_moves() {
		assert!(
			take_over(Attack::None).await,
			"a genuine re-offer stayed with the old session"
		);
		assert!(
			!take_over(Attack::SpoofedAnswer).await,
			"a spoofed answer moved the victim's address"
		);
		assert!(
			!take_over(Attack::RoleSwitch).await,
			"a spoofed request moved the victim's address"
		);
	}

	/// What the peer in [`take_over`] does.
	#[derive(PartialEq)]
	enum Attack {
		/// Lives at the held address, as a peer re-offering from it does.
		None,
		/// Lives elsewhere, and answers the session's checks from the held address once it
		/// nominated, so ICE connects on a spoofed answer.
		SpoofedAnswer,
		/// Lives elsewhere and never nominates. Once the session's check is answered, two
		/// spoofed requests from the held address switch it to controlling, so it nominates
		/// the valid pair on the first and reports the connection on the second.
		RoleSwitch,
	}

	/// Connect a str0m offerer to a new session on a mux where another session holds an
	/// address, as `attack` says, and report whether the new session took that address.
	async fn take_over(attack: Attack) -> bool {
		use crate::ice::{Agent, Socket};
		use kio::clock::Instant;
		use str0m::net::{Protocol, Receive};
		use str0m::{Candidate, Event, Input, Output};

		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let local = mux.local_addr();
		let real = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let real_addr = real.local_addr().unwrap();
		// Kept open so checks sent to the victim land somewhere.
		let victim_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let held = match attack {
			Attack::None => real_addr,
			_ => victim_socket.local_addr().unwrap(),
		};

		let (victim, _victim_inbound, _victim_registration) = mux.register().unwrap();
		let deliver = |data: &[u8], src: SocketAddr| mux.registry.lock().unwrap().dispatch(src, data);
		deliver(&binding_request(&victim), held);

		let now = Instant::now().into_std();
		let (creds, inbound, _registration) = mux.register().unwrap();
		let session = creds.clone();
		let mut answerer = crate::session::rtc_config().set_local_ice_credentials(creds).build(now);
		answerer.add_local_candidate(Candidate::host(local, "udp").unwrap());
		let mut offerer = crate::session::rtc_config().build(now);
		offerer.add_local_candidate(Candidate::host(real_addr, "udp").unwrap());
		let mut api = offerer.sdp_api();
		api.add_media(
			str0m::media::MediaKind::Audio,
			str0m::media::Direction::RecvOnly,
			None,
			None,
			None,
		);
		let (offer, pending) = api.apply().unwrap();
		let answer = answerer.sdp_api().accept_offer(offer).unwrap();
		offerer.sdp_api().accept_answer(pending, answer).unwrap();
		let mut agent = Agent::new(answerer, Socket::new(mux.transmit(), vec![local], inbound).unwrap());

		// A request the session accepts from `held`, which claims it. With `switch`, it also
		// tells the session to control, as a peer with a larger tie-breaker does.
		let spoofed_request = |username: &str, switch: bool| {
			let request = StunMessage::binding_request(username, TransId::new(), !switch, u64::MAX, 1, false);
			let mut buf = vec![0u8; 1024];
			let len = request
				.to_bytes(Some(session.pass.as_bytes()), &mut buf, sha1_hmac)
				.unwrap();
			buf.truncate(len);
			buf
		};

		let mut claimed = attack == Attack::None;
		let mut nominated = false;
		let mut switched = false;
		let mut username = String::new();
		let mut answers: Vec<Vec<u8>> = Vec::new();
		let mut buf = vec![0u8; 2048];
		let connect = async {
			loop {
				let timeout = loop {
					match offerer.poll_output().unwrap() {
						Output::Timeout(timeout) => break timeout,
						Output::Event(_) => {}
						Output::Transmit(transmit) => {
							let data = transmit.contents.to_vec();
							let Ok(message) = StunMessage::parse(&data) else {
								continue;
							};
							if message.is_binding_request() {
								username = message.username().unwrap().to_string();
								if !claimed {
									deliver(&spoofed_request(&username, false), held);
									claimed = true;
								}
								if message.use_candidate() && attack == Attack::RoleSwitch {
									continue;
								}
								nominated |= message.use_candidate();
								deliver(&data, real_addr);
								if nominated {
									for answer in answers.drain(..) {
										deliver(&answer, held);
									}
								}
							} else if attack == Attack::RoleSwitch {
								deliver(&data, real_addr);
								if !switched {
									deliver(&spoofed_request(&username, true), held);
									deliver(&spoofed_request(&username, true), held);
									switched = true;
								}
							} else if nominated {
								deliver(&data, held);
							} else {
								answers.push(data);
							}
						}
					}
				};
				tokio::select! {
					received = real.recv_from(&mut buf) => {
						let (len, src) = received.unwrap();
						let now = Instant::now().into_std();
						if let Ok(receive) = Receive::new(Protocol::Udp, src, real_addr, &buf[..len]) {
							offerer.handle_input(Input::Receive(now, receive)).unwrap();
						}
					}
					_ = kio::clock::sleep_until(Instant::from_std(timeout)) => {
						offerer.handle_input(Input::Timeout(Instant::now().into_std())).unwrap();
					}
					event = agent.next() => {
						if let Event::IceConnectionStateChange(state) = event.unwrap()
							&& state.is_connected()
						{
							return;
						}
					}
				}
			}
		};
		kio::clock::timeout(Duration::from_secs(10), connect)
			.await
			.expect("the session's ICE connects");
		match attack {
			Attack::RoleSwitch => assert!(!nominated && switched, "the offerer nominated"),
			_ => assert!(nominated, "ICE connected before the offerer nominated"),
		}

		let registry = mux.registry.lock().unwrap();
		registry
			.by_addr
			.get(&held)
			.is_some_and(|entry| entry.ufrag == session.ufrag)
	}

	/// A claim survives its holder refreshing the address, so the claimant can still confirm it.
	#[tokio::test]
	async fn a_claim_survives_its_holder_refreshing() {
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let (old, _old_inbound, _old_registration) = mux.register().unwrap();
		let (new, new_inbound, _new_registration) = mux.register().unwrap();
		let (request_old, request_new) = (binding_request(&old), binding_request(&new));
		let address = "127.0.0.1:10001".parse().unwrap();
		let mut registry = mux.registry.lock().unwrap();
		registry.route(address, &Datagram::parse(&request_old));
		registry.route(address, &Datagram::parse(&request_new));
		registry.route(address, &Datagram::parse(&request_old));
		drop(registry);

		new_inbound.route.as_ref().unwrap().confirm(address);
		let [holder, _] = mux.registry.lock().unwrap().route(address, &Datagram::Other);
		assert_eq!(holder.unwrap().ufrag, new.ufrag, "the refresh dropped the claim");
	}

	/// A peer signing from rotating sources holds only its [`MAX_ADDRS`] most recently signed,
	/// keeping one it refreshes, and its end removes them all without touching another session's.
	#[tokio::test]
	async fn a_session_holds_its_most_recent_addresses() {
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let (spoofer, _spoofer_inbound, spoofer_registration) = mux.register().unwrap();
		let (other, _other_inbound, _other_registration) = mux.register().unwrap();
		let (request, request_other) = (binding_request(&spoofer), binding_request(&other));
		let addr = |port: u16| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
		let held_by = |registry: &Registry, port: u16| registry.by_addr.get(&addr(port)).map(|e| e.ufrag.clone());

		let mut registry = mux.registry.lock().unwrap();
		registry.route(addr(1), &Datagram::parse(&request_other));
		// A claim on the other session's address counts too.
		registry.route(addr(1), &Datagram::parse(&request));
		for port in 2..1_000 {
			registry.route(addr(port), &Datagram::parse(&request));
			// Consent checks keep the address in use.
			registry.route(addr(2), &Datagram::parse(&request));
		}
		assert_eq!(registry.by_ufrag[&spoofer.ufrag].addrs.len(), MAX_ADDRS);
		assert_eq!(registry.by_addr.len(), MAX_ADDRS + 1);
		assert!(registry.claims.is_empty(), "the oldest address, a claim, was kept");
		assert_eq!(
			held_by(&registry, 2),
			Some(spoofer.ufrag.clone()),
			"the refreshed address was evicted"
		);
		assert_eq!(held_by(&registry, 999), Some(spoofer.ufrag.clone()));
		assert_eq!(held_by(&registry, 3), None);
		assert_eq!(held_by(&registry, 1), Some(other.ufrag.clone()));
		drop(registry);

		drop(spoofer_registration);
		let registry = mux.registry.lock().unwrap();
		assert_eq!(registry.by_addr.len(), 1);
		assert_eq!(held_by(&registry, 1), Some(other.ufrag.clone()));
	}

	/// A claimant takes the address once its holder ends, confirmed or not.
	#[tokio::test]
	async fn a_claim_outlives_its_holder() {
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let (old, old_inbound, old_registration) = mux.register().unwrap();
		let (new, mut new_inbound, _new_registration) = mux.register().unwrap();
		let (request_old, request_new) = (binding_request(&old), binding_request(&new));
		let address = "127.0.0.1:10001".parse().unwrap();
		let mut registry = mux.registry.lock().unwrap();
		registry.route(address, &Datagram::parse(&request_old));
		registry.route(address, &Datagram::parse(&request_new));
		drop(registry);
		drop((old_inbound, old_registration));

		let mut registry = mux.registry.lock().unwrap();
		let [holder, claimant] = registry.route(address, &Datagram::Other);
		assert!(claimant.is_none());
		holder.unwrap().sender.try_send((vec![1], address)).unwrap();
		drop(registry);
		assert_eq!(new_inbound.packets.try_recv().unwrap().0, [1]);
	}

	/// An IPv4 peer reaching a dual-stack (`[::]`) mux must route to its session
	/// with its source unmapped to the `V4` it really is. Without the
	/// canonicalization the source stays `::ffff:127.0.0.1`, which pairs the peer
	/// against the wrong-family ICE host candidate.
	#[tokio::test]
	async fn dual_stack_mux_routes_an_ipv4_peer_with_a_canonical_source() {
		kio::clock::host_time();
		let bind = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
		let advertise = [
			SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
			SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
		];
		let mux = Mux::bind(bind, &advertise).await.expect("dual-stack bind");
		let port = mux.local_addr().port();
		let (creds, mut rx, registration) = mux.register().unwrap();

		// Dial the mux over IPv4, which a dual-stack socket accepts as v4-mapped.
		let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let peer_addr = peer.local_addr().unwrap();
		let request = binding_request(&creds);
		peer.send_to(&request, (Ipv4Addr::LOCALHOST, port))
			.await
			.expect("IPv4 peer must reach a dual-stack mux");

		let (_data, src) = kio::clock::timeout(Duration::from_secs(5), rx.packets.recv())
			.await
			.expect("the demux must route the IPv4 peer's binding request")
			.expect("session inbox stayed open");

		assert_eq!(src, peer_addr, "an IPv4 peer's source must arrive unmapped");
		assert!(src.is_ipv4());
		drop(registration);
	}

	/// The server end of an in-memory port: what the peer sent, and the pins taken.
	struct Shared {
		local: SocketAddr,
		inbox: Mutex<mpsc::UnboundedReceiver<(Bytes, SocketAddr)>>,
		peer: mpsc::Sender<Packet>,
		pins: Arc<Mutex<Vec<SocketAddr>>>,
		listening: Arc<Mutex<Option<SocketAddr>>>,
	}

	/// Unpins its remote when dropped.
	struct Pinned(Arc<Mutex<Vec<SocketAddr>>>, SocketAddr);

	impl Drop for Pinned {
		fn drop(&mut self) {
			let mut pins = self.0.lock().unwrap();
			let at = pins.iter().position(|pin| *pin == self.1).expect("pinned");
			pins.remove(at);
		}
	}

	impl Transmit for Shared {
		fn try_send(&self, data: &[u8], _dst: SocketAddr) -> io::Result<bool> {
			let _ = self.peer.try_send((data.to_vec(), self.local));
			Ok(true)
		}

		fn send<'a>(&'a self, data: &'a [u8], dst: SocketAddr) -> crate::ice::Sending<'a> {
			Box::pin(std::future::ready(self.try_send(data, dst).map(drop)))
		}

		fn pin(&self, remote: SocketAddr) -> Option<Pin> {
			self.pins.lock().unwrap().push(remote);
			Some(Box::new(Pinned(self.pins.clone(), remote)))
		}
	}

	impl Feed for Shared {
		fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<(Bytes, SocketAddr)>> {
			self.inbox.lock().unwrap().poll_recv(&mut waiter.context())
		}

		fn local_addr(&self) -> Option<SocketAddr> {
			*self.listening.lock().unwrap()
		}
	}

	/// The peer end of an in-memory port, sending to the server's.
	struct Peer {
		local: SocketAddr,
		server: mpsc::UnboundedSender<(Bytes, SocketAddr)>,
	}

	impl Transmit for Peer {
		fn try_send(&self, data: &[u8], _dst: SocketAddr) -> io::Result<bool> {
			let _ = self.server.send((Bytes::copy_from_slice(data), self.local));
			Ok(true)
		}

		fn send<'a>(&'a self, data: &'a [u8], dst: SocketAddr) -> crate::ice::Sending<'a> {
			Box::pin(std::future::ready(self.try_send(data, dst).map(drop)))
		}

		fn pin(&self, _remote: SocketAddr) -> Option<Pin> {
			None
		}
	}

	/// A fed mux with one session, and a str0m peer offering to it over memory: the
	/// session's agent, its registration, the peer's agent, the pins, and the feed's sender.
	struct Fed {
		mux: Mux,
		session: crate::ice::Agent,
		registration: Registration,
		peer: crate::ice::Agent,
		pins: Arc<Mutex<Vec<SocketAddr>>>,
		feed: mpsc::UnboundedSender<(Bytes, SocketAddr)>,
		listening: Arc<Mutex<Option<SocketAddr>>>,
	}

	const SHARED: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 443);
	const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)), 5000);

	fn fed() -> Fed {
		use crate::ice::{Agent, Socket};
		use kio::clock::Instant;
		use str0m::Candidate;

		let (feed, inbox) = mpsc::unbounded_channel();
		let (to_peer, peer_packets) = mpsc::channel(crate::ice::INBOX);
		let pins = Arc::new(Mutex::new(Vec::new()));
		let listening = Arc::new(Mutex::new(Some(SHARED)));
		let shared = Arc::new(Shared {
			local: SHARED,
			inbox: Mutex::new(inbox),
			peer: to_peer,
			pins: pins.clone(),
			listening: listening.clone(),
		});
		let mux = Mux::fed(shared, SHARED, &[]).unwrap();
		assert_eq!(mux.candidates(), [SHARED]);
		let (creds, inbound, registration) = mux.register().unwrap();

		let now = Instant::now().into_std();
		let mut answerer = crate::session::rtc_config().set_local_ice_credentials(creds).build(now);
		answerer.add_local_candidate(Candidate::host(SHARED, "udp").unwrap());
		let mut offerer = crate::session::rtc_config().build(now);
		offerer.add_local_candidate(Candidate::host(PEER, "udp").unwrap());
		let mut api = offerer.sdp_api();
		api.add_media(
			str0m::media::MediaKind::Audio,
			str0m::media::Direction::RecvOnly,
			None,
			None,
			None,
		);
		let (offer, pending) = api.apply().unwrap();
		let answer = answerer.sdp_api().accept_offer(offer).unwrap();
		offerer.sdp_api().accept_answer(pending, answer).unwrap();

		let session = Agent::new(
			answerer,
			Socket::new(mux.transmit(), mux.candidates().to_vec(), inbound).unwrap(),
		);
		let peer = Arc::new(Peer {
			local: PEER,
			server: feed.clone(),
		});
		let peer_inbound = Inbound {
			packets: peer_packets,
			route: None,
		};
		let peer = Agent::new(offerer, Socket::new(peer, vec![PEER], peer_inbound).unwrap());
		Fed {
			mux,
			session,
			registration,
			peer,
			pins,
			feed,
			listening,
		}
	}

	/// Drive both ends until ICE and DTLS are up on both.
	async fn connect(session: &mut crate::ice::Agent, peer: &mut crate::ice::Agent) {
		let connect = async {
			while !(session.rtc().is_connected() && peer.rtc().is_connected()) {
				tokio::select! {
					event = session.next() => { event.unwrap(); }
					event = peer.next() => { event.unwrap(); }
				}
			}
		};
		kio::clock::timeout(Duration::from_secs(10), connect)
			.await
			.expect("ICE and DTLS connect over the feed");
	}

	/// A session on a fed mux connects through the shared port, pins the remote its ICE
	/// selected while it lives, and releases it when it ends.
	#[tokio::test(start_paused = true)]
	async fn a_fed_session_pins_its_selected_pair_while_it_lives() {
		let Fed {
			mux: _mux,
			mut session,
			registration,
			mut peer,
			pins,
			feed: _feed,
			..
		} = fed();
		connect(&mut session, &mut peer).await;
		assert_eq!(*pins.lock().unwrap(), [PEER]);

		drop((session, registration));
		assert!(pins.lock().unwrap().is_empty(), "the ended session kept its pin");
	}

	/// A feed that ends closes its live sessions, releasing their pins, and refuses new ones.
	#[tokio::test(start_paused = true)]
	async fn an_ended_feed_closes_every_session() {
		let Fed {
			mux,
			mut session,
			registration: _registration,
			mut peer,
			pins,
			feed,
			..
		} = fed();
		connect(&mut session, &mut peer).await;

		// The peer holds a sender too, so the feed ends once both are gone.
		drop((feed, peer));
		let ended = kio::clock::timeout(Duration::from_secs(10), async {
			loop {
				if let Err(err) = session.next().await {
					break err;
				}
			}
		})
		.await
		.expect("the session outlived its feed");
		assert!(matches!(ended, crate::ice::Error::Closed), "{ended:?}");
		assert!(pins.lock().unwrap().is_empty(), "the closed session kept its pin");
		assert!(mux.register().is_err(), "an ended feed took a session");
	}

	/// A feed with no listening socket on its advertised address refuses new
	/// sessions and keeps the live ones, then takes sessions again once a listener
	/// returns there.
	#[tokio::test(start_paused = true)]
	async fn a_feed_without_a_listener_refuses_new_sessions() {
		let Fed {
			mux,
			registration: _registration,
			listening,
			..
		} = fed();

		*listening.lock().unwrap() = None;
		assert!(mux.register().is_err(), "a feed with no listener took a session");
		*listening.lock().unwrap() = Some(SocketAddr::new(SHARED.ip(), SHARED.port() + 1));
		assert!(mux.register().is_err(), "a listener on another port took a session");
		assert!(
			mux.registry.lock().unwrap().by_ufrag.len() == 1,
			"the refused session registered"
		);

		*listening.lock().unwrap() = Some(SHARED);
		mux.register().expect("a replacement listener takes sessions again");
	}
}
