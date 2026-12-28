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
//! A signed request proves that its sender knows the session's password, not where it is. So it
//! takes only an address that no live session holds, which spares a new viewer behind a NAT a
//! DTLS retransmit, and otherwise leaves nothing behind.
//!
//! What does prove it is a successful answer to one of the session's own checks
//! ([`Route::check`]): only the address the check went to saw its transaction ID, and only the
//! peer that offered the session can sign the answer. An answer goes to the one session that
//! sent the check. The address then moves to that session once its ICE connects
//! ([`Route::connect`]), or at once if its holder never proved it. So a peer that re-offers from
//! the same address reaches its new session, whatever else signed requests from there. If one
//! address proves two live sessions, it stays with the newer, or each would take it back with its
//! next check. The older gets it once the newer's proof is [`CONSENT`] old, such as when a NAT
//! gave its peer a port that the newer's peer had left.
//!
//! DTLS goes to the holder and to the session that takes over next, because a
//! re-offering peer starts its handshake as soon as its own ICE connects, which can be just
//! before ours does; otherwise its first flight would reach only the abandoned session and
//! wait out a retransmit, as one sent before the peer answered our check still does. The copy
//! counts only once. Media goes to the holder alone.
//!
//! Backpressure mirrors a UDP socket buffer: each session has a bounded inbox
//! and a full inbox drops the datagram (WebRTC tolerates loss). A closed inbox
//! (session ended) gives up its addresses; the [`Registration`] guard the
//! accept path holds for the session's lifetime removes the rest.
//!
//! A session keeps at most [`MAX_ADDRS`] addresses, least recently signed or proved first
//! out, and its last [`CHECKS`] unanswered checks, so it grows only its own short lists, and its
//! end removes its entries without a sweep. An address that proved nothing goes first, so a
//! request never costs the peer the address it is at.
//!
//! A server session runs ICE-lite, so str0m sends no check of its own. Its agent sends one back to
//! each request instead ([`crate::ice`]'s `lite`), and everything above holds for those.
//!
//! A session is pending until its ICE connects. At most [`MAX_PENDING`] are, since anyone who can
//! post an offer makes one: the next evicts the oldest of the source with the most. Connected
//! sessions are never evicted, and count only against the server's own limit, if any.
//!
//! The socket is either bound by the mux, or a port shared with other stacks that
//! feeds the mux the WebRTC media path, such as a QUIC listener's
//! `moq_tokio::quic::demux::WebRtc`. A feed that ends closes every session and
//! refuses new ones, since nothing will reach them again.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
#[cfg(any(feature = "demux", feature = "test-support"))]
use std::task::Poll;
use std::time::Duration;

#[cfg(any(feature = "demux", feature = "test-support"))]
use crate::ice::Transmit;
use crate::ice::{Answer, Inbound, Link, Packet};
#[cfg(any(feature = "demux", feature = "test-support"))]
use bytes::Bytes;
use kio::clock::Instant;
use kuic_sock::udp::{RecvMeta, UdpSocketState};
#[cfg(feature = "demux")]
use moq_tokio::quic::demux::WebRtc;
use str0m::ice::{IceCreds, StunMessage, TransId};
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use crate::{Error, Result};

/// The most addresses one session keeps at once. A peer has a handful of candidates
/// (host per interface, reflexive, relayed), and its consent checks keep the address in
/// use the most recent.
const MAX_ADDRS: usize = 16;

/// The most unanswered checks one session keeps. This covers one check per candidate even at
/// the ICE limit of 100 pairs (RFC 8445 section 6.1.2.5). Unproved sources can also trigger
/// checks, so the oldest outstanding check gives way when the window fills.
const CHECKS: usize = 128;

/// The most sessions whose ICE has yet to connect. Each lasts at most 30 s, so this is over 34
/// abandoned offers a second, while a peer connects within a few round trips.
pub(super) const MAX_PENDING: usize = 1_024;

/// How long an answer proves that a session's peer is at an address, against an older session it
/// answers too. RFC 7675 section 5.1 has consent expire after as long. A peer that is still there
/// answers every few seconds, and str0m gives up one that does not after about 20 s.
const CONSENT: Duration = Duration::from_secs(30);

/// A check a session sent: its transaction ID, and the address it went to.
type Check = (TransId, SocketAddr);

/// Per-session routing table, shared between the demux task and the sessions.
struct Registry {
	/// Checks a STUN message's MESSAGE-INTEGRITY, as str0m does.
	hmac: &'static dyn str0m::crypto::Sha1HmacProvider,
	/// Local ICE ufrag -> session. Populated at registration, the only
	/// way a brand-new peer (STUN binding request) finds its session.
	by_ufrag: HashMap<String, Session>,
	/// Source address -> the sessions its non-STUN packets (DTLS/RTP/RTCP, which
	/// carry no ufrag) go to.
	by_addr: HashMap<SocketAddr, Hold>,
	/// Unanswered check -> the session that sent it, the only one its answer goes to.
	checks: HashMap<Check, Arc<Entry>>,
	/// The sessions whose ICE has yet to connect, by [`Entry::order`], so oldest first. Every other
	/// one in `by_ufrag` connected, so an address that proves its peer moves to it at once.
	pending: BTreeMap<u64, Pending>,
	/// The pending orders of each source, giving its count and oldest even after an
	/// out-of-order connection or cancellation.
	by_source: HashMap<Option<IpAddr>, BTreeSet<u64>>,
	/// One entry per nonempty source, busiest first, breaking ties by oldest offer.
	eviction: BTreeSet<(Reverse<usize>, u64)>,
	/// The most connected sessions, if limited.
	max_sessions: Option<usize>,
	/// How many sessions ever registered, which tells the newer of two.
	registered: u64,
	/// The feed ended: every session was dropped, and no new one registers.
	closed: bool,
}

/// A session whose ICE has yet to connect.
struct Pending {
	ufrag: String,
	/// Who offered it, as [`source_key`] tells sources apart. Offers from an unknown address
	/// count as one source.
	source: Option<IpAddr>,
}

/// What one source of offers is: an IPv4 address, or the IPv6 /64 a single host picks its addresses
/// from.
fn source_key(ip: IpAddr) -> IpAddr {
	match ip.to_canonical() {
		IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX)).into(),
		ip => ip,
	}
}

/// Which session an address belongs to, and how sure that is.
#[derive(Clone)]
enum Hold {
	/// A signed request took it while no live session held it, which proves nothing.
	Signed(Arc<Entry>),
	/// It answered one of the holder's checks, so the holder's peer is there.
	Proved {
		holder: Proof,
		/// The newest session that proved it since and outranks the holder, but waits for its ICE
		/// to connect or the holder to end.
		next: Option<Proof>,
	},
}

/// An address answered a session's check.
#[derive(Clone)]
struct Proof {
	entry: Arc<Entry>,
	/// When it last did.
	at: Instant,
}

impl Proof {
	/// Whether this takes the address from `holder` once connected: from an older session, or
	/// from any whose proof was [`CONSENT`] old when this one was given.
	fn outranks(&self, holder: &Self) -> bool {
		self.entry.order > holder.entry.order || self.at.saturating_duration_since(holder.at) >= CONSENT
	}
}

impl Hold {
	fn holder(&self) -> &Arc<Entry> {
		match self {
			Self::Signed(entry) => entry,
			Self::Proved { holder, .. } => &holder.entry,
		}
	}

	fn next(&self) -> Option<&Arc<Entry>> {
		match self {
			Self::Signed(_) => None,
			Self::Proved { next, .. } => next.as_ref().map(|next| &next.entry),
		}
	}

	fn entries(&self) -> impl Iterator<Item = &Arc<Entry>> {
		std::iter::once(self.holder()).chain(self.next())
	}

	fn names(&self, entry: &Arc<Entry>) -> bool {
		self.entries().any(|named| Arc::ptr_eq(named, entry))
	}
}

/// A registered session, the addresses it holds and the checks it sent.
struct Session {
	entry: Arc<Entry>,
	/// Tells the agent why its inbox ended, if the mux gives the session up.
	failed: oneshot::Sender<crate::ice::Error>,
	/// Every key in `by_addr` naming `entry`, least recently signed or proved first.
	addrs: VecDeque<SocketAddr>,
	/// Every key in `checks` naming `entry`, oldest first.
	checks: VecDeque<Check>,
}

struct Entry {
	/// Greater than every session's that registered before.
	order: u64,
	ufrag: String,
	/// The session's ICE password, which only its peer can sign a binding request with.
	pass: String,
	/// The peer's ICE password from signaling, which it signs its answers with.
	/// Without one, no address can prove the session.
	peer: Option<String>,
	sender: mpsc::Sender<Packet>,
}

/// The shared media socket plus its demux routing table.
///
/// One per [`Server`](crate::server::Server), bound or fed when the server is.
pub(crate) struct Mux {
	/// Sends from the shared socket.
	link: Link,
	/// The address the shared socket is bound to.
	local: SocketAddr,
	registry: Arc<Mutex<Registry>>,
	/// ICE host candidates chosen once at startup.
	candidates: Vec<SocketAddr>,
	/// The task reading the socket or feed, which holds it open until aborted.
	demux: crate::task::Task<()>,
}

impl Drop for Mux {
	fn drop(&mut self) {
		// Release the port once the server and every session it accepted are gone.
		self.demux.abort();
	}
}

/// Removes a session's ufrag entry, its checks and every address it holds when
/// dropped. The accept path hands this to the session task, so the registration
/// lives exactly as long as the session.
pub(crate) struct Registration {
	ufrag: String,
	registry: Arc<Mutex<Registry>>,
}

impl Drop for Registration {
	fn drop(&mut self) {
		self.registry.lock().unwrap().remove(&self.ufrag);
	}
}

/// A session's handle on its routing, which it tells of its checks and its ICE connecting.
pub(crate) struct Route {
	/// The latest [`MAX_ADDRS`], most recent first.
	paths: VecDeque<Path>,
	ufrag: String,
	registry: Arc<Mutex<Registry>>,
}

/// Which local IP a peer reaches a candidate at, and so expects datagrams from.
struct Path {
	// The public candidate can be forwarded to a different local IP. Keep each
	// peer's paths separate, even when it checks several candidates at once.
	peer: SocketAddr,
	candidate: SocketAddr,
	ip: IpAddr,
	/// An answer came this way, so the peer gets what leaves from here.
	proved: bool,
}

impl Route {
	/// `peer` reached `candidate` at `ip`, with an answer to a check if `proved` or a signed request
	/// otherwise. A request does not prove where it is from, so it does not change a proved path,
	/// and pushes one out only if every other is proved too.
	pub(crate) fn learn(&mut self, peer: SocketAddr, candidate: SocketAddr, ip: IpAddr, proved: bool) {
		let peer = crate::ice::canonical(peer);
		let known = (self.paths.iter())
			.position(|path| (path.peer, path.candidate) == (peer, candidate))
			.and_then(|at| self.paths.remove(at));
		let path = known.filter(|path| path.proved && !proved).unwrap_or(Path {
			peer,
			candidate,
			ip,
			proved,
		});
		self.paths.push_front(path);
		if self.paths.len() > MAX_ADDRS {
			// The one just learned, at the front, is the peer's newest; keep it and the IP it
			// reaches us at even against proved paths, or a peer whose every path is proved (16 NAT
			// moves) could never answer its next one. Drop the oldest that no answer proved first.
			let last = self.paths.len() - 1;
			let oldest = (self.paths.iter().rposition(|path| !path.proved))
				.filter(|at| *at > 0)
				.unwrap_or(last);
			self.paths.remove(oldest);
		}
	}

	pub(crate) fn source(&self, peer: SocketAddr, candidate: SocketAddr) -> Option<IpAddr> {
		let pair = (crate::ice::canonical(peer), candidate);
		(self.paths.iter())
			.find(|path| (path.peer, path.candidate) == pair)
			.map(|path| path.ip)
	}

	/// A request for an unknown ufrag can fall through to the address holder.
	pub(crate) fn named_by(&self, request: &StunMessage<'_>) -> bool {
		request.split_username().is_some_and(|(local, _)| self.ufrag == local)
	}

	/// Route the answer to a check here, if it comes from `dst`. Call it before sending the
	/// check, whose answer could otherwise come first. One that is never sent is never answered,
	/// since only `dst` learns its transaction ID.
	pub(crate) fn check(&self, id: TransId, dst: SocketAddr) {
		self.registry.lock().unwrap().check(&self.ufrag, (id, dst));
	}

	/// The session's ICE connected: every address that already proved its peer moves to it, and
	/// one that does later moves at once. `false` if that would exceed the server's session limit,
	/// and the session is gone.
	pub(crate) fn connect(&self) -> bool {
		self.registry.lock().unwrap().connect(&self.ufrag)
	}
}

impl Registry {
	fn new() -> Self {
		Self {
			hmac: rind_str0m::default_provider().sha1_hmac_provider,
			by_ufrag: HashMap::new(),
			by_addr: HashMap::new(),
			checks: HashMap::new(),
			pending: BTreeMap::new(),
			by_source: HashMap::new(),
			eviction: BTreeSet::new(),
			max_sessions: None,
			registered: 0,
			closed: false,
		}
	}

	/// Drop every session, ending each one's inbound, and refuse new ones.
	#[cfg(any(feature = "demux", feature = "test-support"))]
	fn close(&mut self) {
		self.closed = true;
		self.by_ufrag.clear();
		self.by_addr.clear();
		self.checks.clear();
		self.pending.clear();
		self.by_source.clear();
		self.eviction.clear();
	}

	/// Whether every connected session the server allows is.
	fn full(&self) -> bool {
		(self.max_sessions).is_some_and(|max| self.by_ufrag.len() - self.pending.len() >= max)
	}

	/// Remove session `ufrag`, its checks and every address it holds.
	fn remove(&mut self, ufrag: &str) -> Option<Session> {
		let mut session = self.by_ufrag.remove(ufrag)?;
		self.remove_pending(session.entry.order);
		for addr in session.addrs.drain(..) {
			self.release(&session.entry, addr);
		}
		for check in session.checks.drain(..) {
			self.checks.remove(&check);
		}
		Some(session)
	}

	/// End the oldest pending session of the source with the most, or of all if several have as many.
	fn evict(&mut self) {
		let &(_, oldest) = self.eviction.first().expect("full pending table");
		let ufrag = self.remove_pending(oldest).expect("indexed pending session").ufrag;
		tracing::debug!(%ufrag, "evicted a pending session for a newer one");
		if let Some(session) = self.remove(&ufrag) {
			let _ = session.failed.send(crate::ice::Error::Full);
		}
	}

	/// Add a session offered from `source`, evicting one if too many are pending. Returns what
	/// tells its agent why the session ended early.
	fn register(
		&mut self,
		creds: &IceCreds,
		peer: Option<String>,
		source: Option<IpAddr>,
		sender: mpsc::Sender<Packet>,
	) -> oneshot::Receiver<crate::ice::Error> {
		if self.pending.len() >= MAX_PENDING {
			self.evict();
		}
		let (failed, failure) = oneshot::channel();
		self.registered += 1;
		let source = source.map(source_key);
		self.pending.insert(
			self.registered,
			Pending {
				ufrag: creds.ufrag.clone(),
				source,
			},
		);
		let order = self.registered;
		self.update_source(source, |orders| orders.insert(order));
		let entry = Arc::new(Entry {
			order: self.registered,
			ufrag: creds.ufrag.clone(),
			pass: creds.pass.clone(),
			peer,
			sender,
		});
		self.by_ufrag.insert(
			creds.ufrag.clone(),
			Session {
				entry,
				failed,
				addrs: VecDeque::new(),
				checks: VecDeque::new(),
			},
		);
		failure
	}

	/// Keep the eviction order in sync without recounting pending sessions under the demux lock.
	fn update_source(&mut self, source: Option<IpAddr>, change: impl FnOnce(&mut BTreeSet<u64>) -> bool) {
		let orders = self.by_source.entry(source).or_default();
		if let Some(&oldest) = orders.first() {
			self.eviction.remove(&(Reverse(orders.len()), oldest));
		}
		let changed = change(orders);
		debug_assert!(changed);
		if let Some(&oldest) = orders.first() {
			self.eviction.insert((Reverse(orders.len()), oldest));
		} else {
			self.by_source.remove(&source);
		}
	}

	fn remove_pending(&mut self, order: u64) -> Option<Pending> {
		let pending = self.pending.remove(&order)?;
		self.update_source(pending.source, |orders| orders.remove(&order));
		Some(pending)
	}

	/// The sessions a datagram from `src` goes to, and whether the first one's peer signed it.
	///
	/// A binding request goes to the session it names. Signed with that session's password,
	/// it takes `src` if no live session holds it. An answer goes to the session whose check it
	/// answers, or nobody, and proves that its peer is at `src` if it succeeded and the peer signed
	/// it. DTLS goes to the holder and the session that takes over next; media to the holder.
	fn route(&mut self, src: SocketAddr, datagram: &Datagram, now: Instant) -> ([Option<Arc<Entry>>; 2], bool) {
		match datagram {
			Datagram::Request(request) => {
				let named = (request.split_username())
					.and_then(|(local, _remote)| self.by_ufrag.get(local))
					.map(|session| session.entry.clone());
				let Some(entry) = named else {
					return ([self.hold(src).map(|hold| hold.holder().clone()), None], false);
				};
				let hmac = self.hmac;
				let signed = request.verify(entry.pass.as_bytes(), |key, payloads| hmac.sha1_hmac(key, payloads));
				if signed {
					let held = match self.hold(src) {
						Some(hold) => hold.names(&entry),
						None => {
							self.by_addr.insert(src, Hold::Signed(entry.clone()));
							true
						}
					};
					if held {
						self.touch(&entry, src);
					}
				}
				([Some(entry), None], signed)
			}
			Datagram::Answer(answer) => {
				let check = (answer.id(), src);
				let Some(entry) = self.checks.get(&check).cloned() else {
					return ([None, None], false);
				};
				// FFmpeg answers any check it hears, so the peer's signature is what tells that the
				// check reached the session's own peer.
				let proved = (entry.peer.as_deref()).is_some_and(|peer| answer.succeeded(peer, self.hmac));
				// One the peer did not sign proves nothing, so the check still waits for the peer's own.
				if proved {
					self.settle(&entry, check);
					if !entry.sender.is_closed() {
						self.prove(
							Proof {
								entry: entry.clone(),
								at: now,
							},
							src,
						);
					}
				}
				([Some(entry), None], proved)
			}
			Datagram::Dtls => {
				let hold = self.hold(src);
				let next = hold.and_then(|hold| hold.next().cloned());
				([hold.map(|hold| hold.holder().clone()), next], false)
			}
			Datagram::Other => ([self.hold(src).map(|hold| hold.holder().clone()), None], false),
		}
	}

	/// Record `check`, sent by session `ufrag`, forgetting its oldest past [`CHECKS`].
	fn check(&mut self, ufrag: &str, check: Check) {
		let Some(session) = self.by_ufrag.get_mut(ufrag) else {
			return;
		};
		if self.checks.insert(check, session.entry.clone()).is_some() {
			return;
		}
		session.checks.push_back(check);
		if session.checks.len() > CHECKS {
			let oldest = session.checks.pop_front().expect("over the limit");
			self.checks.remove(&oldest);
		}
	}

	/// Forget `check`, sent by `entry`, whose peer answered it.
	fn settle(&mut self, entry: &Arc<Entry>, check: Check) {
		self.checks.remove(&check);
		if let Some(session) = self.by_ufrag.get_mut(&entry.ufrag) {
			session.checks.retain(|sent| *sent != check);
		}
	}

	/// Session `ufrag`'s ICE connected: take every address that waited for it. `false` if that
	/// would exceed the limit, and it was removed.
	fn connect(&mut self, ufrag: &str) -> bool {
		let full = self.full();
		let Some(session) = self.by_ufrag.get(ufrag) else {
			// It ended meanwhile, which its inbox tells the agent.
			return true;
		};
		let (entry, addrs) = (session.entry.clone(), session.addrs.clone());
		if !self.pending.contains_key(&entry.order) {
			return true;
		}
		if full {
			self.remove(ufrag);
			return false;
		}
		self.remove_pending(entry.order);
		for src in addrs {
			if let Some(Hold::Proved { next: Some(next), .. }) = self.by_addr.get(&src)
				&& Arc::ptr_eq(&next.entry, &entry)
			{
				// Connecting says nothing about where the peer is, so the proof keeps its age.
				self.prove(next.clone(), src);
			}
		}
		true
	}

	/// `src` gave a session `proof` that its peer is there: the session takes the address from one that
	/// never proved it, and once its ICE connected from one it outranks.
	fn prove(&mut self, proof: Proof, src: SocketAddr) {
		let entry = proof.entry.clone();
		if !self.by_ufrag.contains_key(&entry.ufrag) {
			return;
		}
		let connected = !self.pending.contains_key(&entry.order);
		let before = self.hold(src).cloned();
		let after = match &before {
			None | Some(Hold::Signed(_)) => Hold::Proved {
				holder: proof,
				next: None,
			},
			Some(Hold::Proved { holder, next }) => {
				let takes = Arc::ptr_eq(&holder.entry, &entry) || connected && proof.outranks(holder);
				let holder = if takes { &proof } else { holder };
				let next = (next.iter().chain([&proof]))
					.filter(|next| next.outranks(holder))
					.max_by_key(|next| next.entry.order);
				Hold::Proved {
					holder: holder.clone(),
					next: next.cloned(),
				}
			}
		};
		self.by_addr.insert(src, after.clone());
		for lost in before.iter().flat_map(Hold::entries).filter(|lost| !after.names(lost)) {
			self.forget(&lost.ufrag, src);
		}
		if after.names(&entry) {
			self.touch(&entry, src);
		}
	}

	/// List `src`, which names `entry`, as its most recent address. Past [`MAX_ADDRS`] it gives up
	/// the least recent one that only a request took, or if there is none, that it proved.
	fn touch(&mut self, entry: &Arc<Entry>, src: SocketAddr) {
		let Some(session) = self.by_ufrag.get_mut(&entry.ufrag) else {
			return;
		};
		session.addrs.retain(|addr| *addr != src);
		session.addrs.push_back(src);
		if session.addrs.len() > MAX_ADDRS {
			let signed = |addr| matches!(self.by_addr.get(addr), Some(Hold::Signed(_)));
			let oldest = session.addrs.iter().position(signed).unwrap_or(0);
			let oldest = session.addrs.remove(oldest).expect("over the limit");
			self.release(entry, oldest);
		}
	}

	/// Drop `addr` from session `ufrag`'s list, once `by_addr` no longer names it.
	fn forget(&mut self, ufrag: &str, addr: SocketAddr) {
		if let Some(session) = self.by_ufrag.get_mut(ufrag) {
			session.addrs.retain(|held| *held != addr);
		}
	}

	/// Remove `entry` from `addr`, which goes to the next session it proved, or to nobody.
	fn release(&mut self, entry: &Arc<Entry>, addr: SocketAddr) {
		let Some(hold) = self.by_addr.get_mut(&addr).filter(|hold| hold.names(entry)) else {
			return;
		};
		match hold {
			Hold::Proved {
				holder,
				next: next @ Some(_),
			} => {
				let next = next.take().expect("matched");
				if Arc::ptr_eq(&holder.entry, entry) {
					*holder = next;
				}
			}
			Hold::Signed(_) | Hold::Proved { next: None, .. } => {
				self.by_addr.remove(&addr);
			}
		}
	}

	/// The live sessions `src` belongs to, once every one that ended gave it up.
	fn hold(&mut self, src: SocketAddr) -> Option<&Hold> {
		let ended = |hold: &Hold| hold.entries().find(|entry| entry.sender.is_closed()).cloned();
		while let Some(ended) = self.by_addr.get(&src).and_then(ended) {
			self.release(&ended, src);
			self.forget(&ended.ufrag, src);
		}
		self.by_addr.get(&src)
	}
}

/// What a datagram is, as far as routing it goes.
enum Datagram<'a> {
	/// A STUN binding request, which names its session.
	Request(Box<StunMessage<'a>>),
	/// An answer to a check, successful or not.
	Answer(Answer<'a>),
	/// A DTLS record (RFC 7983).
	Dtls,
	/// Traffic for the address holder, including STUN keepalives, RTP and RTCP.
	Other,
}

impl<'a> Datagram<'a> {
	fn parse(data: &'a [u8]) -> Self {
		// Only STUN starts with 0..=3 (RFC 7983), so media skips the parse.
		match data.first() {
			Some(0..=3) => {}
			Some(20..=63) => return Self::Dtls,
			_ => return Self::Other,
		}
		match StunMessage::parse(data) {
			Ok(message) if message.is_binding_request() => Self::Request(Box::new(message)),
			_ => match Answer::parse(data) {
				Some(answer) => Self::Answer(answer),
				None => Self::Other,
			},
		}
	}
}

/// Ask the kernel which source it would use for a documentation address.
/// UDP connect sends no packet. An offline host can still serve loopback.
fn routed_ip(destination: IpAddr) -> Option<IpAddr> {
	let bind = match destination {
		IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
		IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
	};
	let socket = std::net::UdpSocket::bind((bind, 0)).ok()?;
	socket.connect((destination, 9)).ok()?;
	Some(socket.local_addr().ok()?.ip())
}

/// Keep loopback for local peers and include the routed address of each family
/// the wildcard socket serves. Firefox does not pair its LAN address with loopback.
fn server_candidates(
	advertise: &[SocketAddr],
	local: SocketAddr,
	route: impl Fn(IpAddr) -> Option<IpAddr>,
) -> Result<Vec<SocketAddr>> {
	let mut candidates = crate::session::advertised_candidates(advertise, local)?;
	if !advertise.is_empty() || !local.ip().is_unspecified() {
		return Ok(candidates);
	}

	let mut add = |destination| {
		if let Some(ip) = route(destination)
			&& !ip.is_loopback()
			&& !matches!(ip, IpAddr::V4(v4) if v4.is_link_local())
			&& !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
		{
			let addr = SocketAddr::new(ip, local.port());
			if str0m::Candidate::host(addr, "udp").is_ok() {
				candidates.push(addr);
			}
		}
	};
	add(Ipv4Addr::new(192, 0, 2, 1).into());
	if local.is_ipv6() {
		add(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into());
	}
	Ok(candidates)
}

impl Mux {
	/// Bind the shared socket to `udp_bind` and spawn the demux task. The
	/// advertised candidates are `ice_candidates` as given (a port of 0 taking
	/// the bound port), or the bound address when none are configured. An
	/// unspecified bind advertises loopback and the host's routed addresses.
	pub(crate) async fn bind(udp_bind: SocketAddr, ice_candidates: &[SocketAddr]) -> Result<Self> {
		let socket = kuic_sock::bind::udp(kuic_sock::bind::Udp::new(udp_bind))?;
		socket.set_nonblocking(true)?;
		let socket = Arc::new(UdpSocket::from_std(socket)?);
		#[cfg(windows)]
		crate::session::ignore_icmp_unreachable(&socket)?;
		let local = socket.local_addr()?;
		let state = Arc::new(UdpSocketState::new(socket.as_ref().into())?);
		let candidates = server_candidates(ice_candidates, local, routed_ip)?;

		tracing::info!(?candidates, bound = %local, "webrtc media mux listening");
		let link = Link::Udp {
			socket: socket.clone(),
			state: Some(state.clone()),
		};
		Ok(Self::start(link, local, candidates, move |registry| {
			demux(socket, state, registry)
		}))
	}

	/// Serve the WebRTC media path a listener on a shared port diverts to `webrtc`,
	/// answering through that port. Candidates are chosen as [`Self::bind`] does, against
	/// the port's address.
	#[cfg(feature = "demux")]
	pub(crate) fn feed(webrtc: WebRtc, ice_candidates: &[SocketAddr]) -> Result<Self> {
		let local = webrtc
			.local_addr()
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the webrtc feed has no listening socket"))?;
		// ICE on a real socket races the network on the host clock.
		kio::clock::host_time();
		Self::fed(Arc::new(webrtc), local, ice_candidates)
	}

	#[cfg(feature = "test-support")]
	pub(crate) fn simulated(socket: kuic::sim::udp::Socket) -> Result<Self> {
		let addr = socket.local_addr();
		Self::fed(Arc::new(socket), addr, &[])
	}

	#[cfg(feature = "test-support")]
	pub(crate) fn assert_idle(&self) {
		let registry = self.registry.lock().unwrap();
		assert!(registry.by_ufrag.is_empty() && registry.by_addr.is_empty() && registry.checks.is_empty());
		assert!(registry.pending.is_empty() && registry.by_source.is_empty() && registry.eviction.is_empty());
	}

	/// The source of each pending session, oldest first.
	#[cfg(all(test, feature = "server", feature = "client"))]
	pub(crate) fn pending_sources(&self) -> Vec<Option<IpAddr>> {
		let registry = self.registry.lock().unwrap();
		registry.pending.values().map(|pending| pending.source).collect()
	}

	/// Allow at most `max` connected sessions, or any number.
	pub(crate) fn limit(&self, max: Option<usize>) {
		self.registry.lock().unwrap().max_sessions = max;
	}

	/// Serve the datagrams `feed` delivers, sending through it, on a port bound at `local`.
	#[cfg(any(feature = "demux", feature = "test-support"))]
	fn fed<F: Feed>(feed: Arc<F>, local: SocketAddr, ice_candidates: &[SocketAddr]) -> Result<Self> {
		let candidates = server_candidates(ice_candidates, local, routed_ip)?;
		tracing::info!(?candidates, shared = %local, "webrtc media mux fed from a shared port");
		let link = Link::Shared(feed.clone());
		Ok(Self::start(link, local, candidates, move |registry| {
			follow(feed, registry)
		}))
	}

	/// Run `reader`, which routes what reaches the shared socket into the registry, until
	/// the mux drops.
	fn start<R: Future<Output = ()> + Send + 'static>(
		link: Link,
		local: SocketAddr,
		candidates: Vec<SocketAddr>,
		reader: impl FnOnce(Arc<Mutex<Registry>>) -> R,
	) -> Self {
		let registry = Arc::new(Mutex::new(Registry::new()));
		let demux = crate::task::Task::spawn(reader(registry.clone()));
		Self {
			link,
			local,
			registry,
			candidates,
			demux,
		}
	}

	/// The address the shared socket is bound to.
	pub(crate) fn local_addr(&self) -> SocketAddr {
		self.local
	}

	/// Mint ICE credentials for a new session and register its inbox. `peer` is the
	/// peer's ICE password from its offer, which it signs its answers with, and `source` the
	/// address it posted the offer from, if known. Returns
	/// the credentials (set on the session's [`Rtc`](str0m::Rtc) so the demux's
	/// ufrag lookup matches), the inbox receiver the session reads from, and a
	/// [`Registration`] guard the session task must hold for its lifetime. Fails
	/// once a feed ended, or while the server is at its session limit.
	pub(crate) fn register(
		&self,
		peer: Option<String>,
		source: Option<IpAddr>,
	) -> Result<(IceCreds, Inbound, Registration)> {
		let creds = IceCreds::new();
		let (tx, rx) = mpsc::channel(crate::ice::INBOX);
		let mut registry = self.registry.lock().unwrap();
		if registry.closed {
			return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the webrtc feed ended").into());
		}
		if registry.full() {
			return Err(Error::SessionLimit);
		}
		let failure = registry.register(&creds, peer, source, tx);
		drop(registry);
		let registration = Registration {
			ufrag: creds.ufrag.clone(),
			registry: self.registry.clone(),
		};
		let route = Route {
			paths: VecDeque::new(),
			ufrag: creds.ufrag.clone(),
			registry: self.registry.clone(),
		};
		let inbound = Inbound {
			packets: rx,
			route: Some(route),
			failure: Some(failure),
		};
		Ok((creds, inbound, registration))
	}

	/// Whether the configured connected-session limit is already full.
	pub(crate) fn is_full(&self) -> bool {
		self.registry.lock().unwrap().full()
	}

	/// The shared socket, handed to each session for sending.
	pub(crate) fn socket(&self) -> Link {
		self.link.clone()
	}

	/// ICE host candidates to advertise in the SDP answer.
	pub(crate) fn candidates(&self) -> &[SocketAddr] {
		&self.candidates
	}
}

/// Read the shared socket forever, routing each datagram to its session.
async fn demux(socket: Arc<UdpSocket>, state: Arc<UdpSocketState>, registry: Arc<Mutex<Registry>>) {
	let mut buf = vec![0u8; 65_535];
	loop {
		let mut meta = RecvMeta::default();
		match socket
			.async_io(Interest::READABLE, || {
				state.recv(
					socket.as_ref().into(),
					&mut [IoSliceMut::new(&mut buf)],
					std::slice::from_mut(&mut meta),
				)
			})
			.await
		{
			Ok(0) => continue,
			Ok(_) => {}
			// recv errors on UDP are typically transient (e.g. an ICMP
			// port-unreachable surfacing as ECONNREFUSED); keep serving.
			Err(err) => {
				tracing::warn!(%err, "webrtc media mux recv failed");
				continue;
			}
		};
		// GRO may deliver several datagrams in one read. An empty UDP packet has zero stride.
		for data in buf[..meta.len].chunks(meta.stride.max(1)) {
			dispatch(&registry, meta.addr, meta.dst_ip, data);
		}
	}
}

/// Deliver a datagram from `src` that reached `dst_ip` to its sessions.
fn dispatch(registry: &Mutex<Registry>, src: SocketAddr, dst_ip: Option<IpAddr>, data: &[u8]) {
	// A dual-stack bind reports IPv4 peers as `::ffff:a.b.c.d`; unmap before
	// this address becomes a registry key or reaches ICE (see `crate::ice::canonical`).
	let src = crate::ice::canonical(src);
	let datagram = Datagram::parse(data);
	let (targets, signed) = registry.lock().unwrap().route(src, &datagram, Instant::now());
	// DTLS that two sessions receive counts once.
	let mut counted = false;
	for entry in targets.into_iter().flatten() {
		// A full inbox drops the packet, just like a UDP socket.
		let sent = entry.sender.try_send(Packet {
			data: data.to_vec(),
			src,
			dst_ip,
			signed,
			copy: counted,
		});
		counted |= sent.is_ok();
	}
}

/// A datagram a [`Feed`] delivers: its contents, its source, and the local IP it reached.
#[cfg(any(feature = "demux", feature = "test-support"))]
type Fed = (Bytes, SocketAddr, Option<IpAddr>);

/// A port shared with other stacks, which delivers the WebRTC media path and sends
/// replies from the same port.
#[cfg(any(feature = "demux", feature = "test-support"))]
trait Feed: Transmit {
	/// The next datagram, or `None` once nothing more will arrive.
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Fed>>;
}

#[cfg(feature = "test-support")]
impl Feed for kuic::sim::udp::Socket {
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Fed>> {
		self.poll_recv(waiter)
			.map(|d| Some((d.contents.into(), d.from, Some(self.local_addr().ip()))))
	}
}

#[cfg(feature = "demux")]
impl Feed for WebRtc {
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Fed>> {
		WebRtc::poll_recv(self, waiter).map(|datagram| datagram.map(|d| (d.data, d.remote, d.local)))
	}
}

// The listener's socket wakes every sender blocked on it, so any number may wait.
#[cfg(feature = "demux")]
impl Transmit for WebRtc {
	fn poll_send(&self, waiter: &kio::Waiter, transmit: &kuic_sock::udp::Transmit<'_>) -> Poll<io::Result<()>> {
		WebRtc::poll_send(self, waiter, transmit)
	}

	fn pin(&self, remote: SocketAddr) -> crate::ice::Pin {
		Box::new(WebRtc::pin(self, remote))
	}
}

/// Route everything `feed` delivers until it ends, then close every session.
#[cfg(any(feature = "demux", feature = "test-support"))]
async fn follow<F: Feed>(feed: Arc<F>, registry: Arc<Mutex<Registry>>) {
	// Listeners on other threads can keep the feed ready forever, and tokio's budget cannot
	// see a kio poll, so this yields on its own to let the sessions it feeds run.
	let mut budget = kio::coop::Budget::new(64);
	loop {
		let next = kio::wait(|waiter| {
			std::task::ready!(budget.poll_yield(waiter));
			feed.poll_recv(waiter)
		});
		let Some((data, src, dst_ip)) = next.await else {
			break;
		};
		dispatch(&registry, src, dst_ip, &data);
	}
	tracing::warn!("the webrtc feed ended: its shared port's listener is gone, so every session closes");
	registry.lock().unwrap().close();
}

#[cfg(any(test, feature = "_fuzz"))]
pub(crate) mod fuzz;

#[cfg(all(test, target_os = "linux"))]
mod reply;

#[cfg(all(test, windows))]
mod windows;

#[cfg(test)]
mod candidates;

#[cfg(test)]
mod pending;

#[cfg(test)]
mod proof;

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
	pub(super) fn binding_request(creds: &IceCreds) -> Vec<u8> {
		let username = format!("{}:peer", creds.ufrag);
		let msg = StunMessage::binding_request(&username, TransId::new(), true, 0, 0, false);
		let mut buf = vec![0u8; 1024];
		let len = msg
			.to_bytes(Some(creds.pass.as_bytes()), &mut buf, sha1_hmac)
			.expect("serialize binding request");
		buf.truncate(len);
		buf
	}

	/// The successful answer to check `id` of a peer whose ICE password is `password`.
	pub(super) fn binding_reply(id: TransId, password: &str) -> Vec<u8> {
		let mut buf = vec![0u8; 1024];
		let len = StunMessage::binding_reply(id, "192.0.2.1:4000".parse().unwrap())
			.to_bytes(Some(password.as_bytes()), &mut buf, sha1_hmac)
			.expect("serialize binding reply");
		buf.truncate(len);
		buf
	}

	#[tokio::test]
	async fn routes_per_peer_until_unregistered() {
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let (a, mut inbound_a, registration_a) = mux.register(None, None).unwrap();
		let (b, mut inbound_b, _registration_b) = mux.register(None, None).unwrap();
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
		assert!(registry.route(address_a, &parse(&request_unknown), Instant::now()).0[0].is_none());
		registry.route(address_a, &parse(&request_a), Instant::now()).0[0]
			.clone()
			.unwrap()
			.sender
			.try_send(Packet::new(vec![1], address_a))
			.unwrap();
		// A cached address routes without a ufrag.
		registry.route(address_a, &Datagram::Other, Instant::now()).0[0]
			.clone()
			.unwrap()
			.sender
			.try_send(Packet::new(vec![2], address_a))
			.unwrap();
		registry.route(address_b, &parse(&request_b), Instant::now()).0[0]
			.clone()
			.unwrap()
			.sender
			.try_send(Packet::new(vec![3], address_b))
			.unwrap();
		drop(registry);
		assert_eq!(inbound_a.packets.try_recv().unwrap().data, [1]);
		assert_eq!(inbound_a.packets.try_recv().unwrap().data, [2]);
		assert_eq!(inbound_b.packets.try_recv().unwrap().data, [3]);

		// Unregister even while an inbox is still held: cached addresses cannot
		// keep routing traffic after the peer ends.
		drop(registration_a);
		let mut registry = mux.registry.lock().unwrap();
		assert!(registry.route(address_a, &Datagram::Other, Instant::now()).0[0].is_none());
		assert!(registry.route(address_a, &parse(&request_a), Instant::now()).0[0].is_none());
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
		/// Lives elsewhere, and answers the session's checks from the held address too once it
		/// nominated.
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

		let deliver = |data: &[u8], src: SocketAddr| {
			let (targets, _) = mux
				.registry
				.lock()
				.unwrap()
				.route(src, &Datagram::parse(data), Instant::now());
			for entry in targets.iter().flatten() {
				let _ = entry.sender.try_send(Packet::new(data.to_vec(), src));
			}
			targets.iter().flatten().count()
		};
		// The victim's peer proved it is there, so only another proof can move the address.
		let password = "victim".to_string();
		let (victim, victim_inbound, _victim_registration) = mux.register(Some(password.clone()), None).unwrap();
		deliver(&binding_request(&victim), held);
		let id = TransId::new();
		victim_inbound.route.as_ref().unwrap().check(id, held);
		deliver(&binding_reply(id, &password), held);

		let now = Instant::now().into_std();
		let peer = IceCreds::new();
		let (creds, inbound, _registration) = mux.register(Some(peer.pass.clone()), None).unwrap();
		let session = creds.clone();
		let mut answerer = crate::session::rtc_config().set_local_ice_credentials(creds).build(now);
		answerer.add_local_candidate(Candidate::host(local, "udp").unwrap());
		let mut offerer = crate::session::rtc_config().set_local_ice_credentials(peer).build(now);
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
		let mut agent = Agent::new(answerer, Socket::new(mux.socket(), vec![local], inbound).unwrap()).unwrap();

		// A request the session accepts from `held`. With `switch`, it also tells the
		// session to control, as a peer with a larger tie-breaker does.
		let spoofed_request = |username: &str, switch: bool| {
			let request = StunMessage::binding_request(username, TransId::new(), !switch, u64::MAX, 1, false);
			let mut buf = vec![0u8; 1024];
			let len = request
				.to_bytes(Some(session.pass.as_bytes()), &mut buf, sha1_hmac)
				.unwrap();
			buf.truncate(len);
			buf
		};

		// Only the address a check went to answers it.
		let respond = |answer: &[u8]| {
			if attack == Attack::SpoofedAnswer {
				assert_eq!(deliver(answer, held), 0, "a spoofed answer reached a session");
			}
			deliver(answer, real_addr);
		};

		let mut requested = attack == Attack::None;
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
								if !requested {
									deliver(&spoofed_request(&username, false), held);
									requested = true;
								}
								if message.use_candidate() && attack == Attack::RoleSwitch {
									continue;
								}
								nominated |= message.use_candidate();
								deliver(&data, real_addr);
								if nominated {
									for answer in answers.drain(..) {
										respond(&answer);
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
								respond(&data);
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
			.is_some_and(|hold| hold.holder().ufrag == session.ufrag)
	}

	/// A peer signing from rotating sources holds only its [`MAX_ADDRS`] most recently signed,
	/// keeping one it refreshes, and its end removes them all without touching another session's.
	#[tokio::test]
	async fn a_session_holds_its_most_recent_addresses() {
		let mux = Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap();
		let (spoofer, _spoofer_inbound, spoofer_registration) = mux.register(None, None).unwrap();
		let (other, _other_inbound, _other_registration) = mux.register(None, None).unwrap();
		let (request, request_other) = (binding_request(&spoofer), binding_request(&other));
		let addr = |port: u16| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
		let held_by = |registry: &Registry, port: u16| {
			registry
				.by_addr
				.get(&addr(port))
				.map(|hold| hold.holder().ufrag.clone())
		};

		let mut registry = mux.registry.lock().unwrap();
		registry.route(addr(1), &Datagram::parse(&request_other), Instant::now());
		// Another session's address is not its to keep.
		registry.route(addr(1), &Datagram::parse(&request), Instant::now());
		assert!(registry.by_ufrag[&spoofer.ufrag].addrs.is_empty());
		for port in 2..1_000 {
			registry.route(addr(port), &Datagram::parse(&request), Instant::now());
			// Consent checks keep the address in use.
			registry.route(addr(2), &Datagram::parse(&request), Instant::now());
		}
		assert_eq!(registry.by_ufrag[&spoofer.ufrag].addrs.len(), MAX_ADDRS);
		assert_eq!(registry.by_addr.len(), MAX_ADDRS + 1);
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
		let (creds, mut rx, registration) = mux.register(None, None).unwrap();

		// Dial the mux over IPv4, which a dual-stack socket accepts as v4-mapped.
		let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let peer_addr = peer.local_addr().unwrap();
		let request = binding_request(&creds);
		peer.send_to(&request, (Ipv4Addr::LOCALHOST, port))
			.await
			.expect("IPv4 peer must reach a dual-stack mux");

		let Packet { src, .. } = kio::clock::timeout(Duration::from_secs(5), rx.packets.recv())
			.await
			.expect("the demux must route the IPv4 peer's binding request")
			.expect("session inbox stayed open");

		assert_eq!(src, peer_addr, "an IPv4 peer's source must arrive unmapped");
		assert!(src.is_ipv4());
		drop(registration);
	}
}

#[cfg(test)]
mod feed;

#[cfg(test)]
mod model;
