//! A fed mux over an in-memory port: a session connects through it, pins the pair its
//! ICE selected, follows ICE to another pair, and ends with the feed.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use kio::clock::Instant;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::*;
use crate::ice::{Agent, MAX_CANDIDATES, Socket};

const SHARED: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)), 443);
/// Another IP of the server's host, which it does not offer.
const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));
/// The peer's preferred host candidate, added first.
const PREFERRED: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 7)), 5000);
const FALLBACK: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 8)), 5000);

/// A datagram to the peer: its contents, and the address of the peer's it goes to.
type Wire = (Vec<u8>, SocketAddr);

/// What the network delivers beside the peer's own datagrams.
#[derive(Clone, Copy, PartialEq)]
enum Extra {
	/// An answer to each of the session's checks that its peer did not sign, before the peer's own.
	Answers,
	/// Each of the peer's requests again, from [`MAX_ADDRS`] other addresses and to [`OTHER`].
	Repeats,
	/// Each of the peer's requests again, from more sources than ICE holds ([`MAX_CANDIDATES`]).
	Spread,
}

/// What both ends of the in-memory network share.
#[derive(Clone, Default)]
struct Net {
	/// The peer addresses the network drops everything to and from.
	blocked: Arc<Mutex<Vec<SocketAddr>>>,
	extra: Arc<Mutex<Option<Extra>>>,
	/// The peer is behind a NAT, which drops what does not come from the IP it sent to.
	nat: Arc<AtomicBool>,
	/// The remotes pinned to WebRTC, one entry per live pin.
	pins: Arc<Mutex<Vec<SocketAddr>>>,
	/// The routing table of the mux the port feeds.
	registry: Arc<OnceLock<Arc<Mutex<Registry>>>>,
	/// Every address the session sent a non-STUN (DTLS/RTP) datagram to.
	media_to: Arc<Mutex<Vec<SocketAddr>>>,
	/// How many datagrams the session sent to each address.
	sent_to: Arc<Mutex<HashMap<SocketAddr, usize>>>,
}

impl Net {
	fn blocks(&self, addr: SocketAddr) -> bool {
		self.blocked.lock().unwrap().contains(&addr)
	}

	/// Drop everything to and from `addr` from now on.
	fn block(&self, addr: SocketAddr) {
		self.blocked.lock().unwrap().push(addr);
	}

	/// Let every address through again.
	fn unblock(&self) {
		self.blocked.lock().unwrap().clear();
	}

	fn adds(&self, extra: Extra) -> bool {
		*self.extra.lock().unwrap() == Some(extra)
	}

	fn pins(&self) -> Vec<SocketAddr> {
		self.pins.lock().unwrap().clone()
	}
}

/// The shared port's server end, which the mux is fed from.
struct Port {
	net: Net,
	inbox: Mutex<UnboundedReceiver<Fed>>,
	peer: UnboundedSender<Wire>,
}

/// Releases one pin of its remote when dropped.
struct Pinned(Net, SocketAddr);

impl Drop for Pinned {
	fn drop(&mut self) {
		let mut pins = self.0.pins.lock().unwrap();
		let at = pins.iter().position(|pin| *pin == self.1).expect("pinned");
		pins.remove(at);
	}
}

impl Transmit for Port {
	fn poll_send(&self, _waiter: &kio::Waiter, transmit: &kuic_sock::udp::Transmit<'_>) -> Poll<io::Result<()>> {
		let dst = transmit.destination;
		assert_eq!(
			dst,
			crate::ice::canonical(dst),
			"a shared port maps destinations itself"
		);
		if let Ok(message) = StunMessage::parse(transmit.contents)
			&& message.is_binding_request()
			&& let Some(registry) = self.net.registry.get()
		{
			assert!(
				registry.lock().unwrap().checks.contains_key(&(message.trans_id(), dst)),
				"a check left before its answer had a route"
			);
		}
		*self.net.sent_to.lock().unwrap().entry(dst).or_default() += 1;
		// A STUN message starts with a byte of at most 3; DTLS and RTP start higher (RFC 7983).
		if transmit.contents.first().is_some_and(|first| *first > 3) {
			self.net.media_to.lock().unwrap().push(dst);
		}
		let filtered = self.net.nat.load(Relaxed) && transmit.src_ip != Some(SHARED.ip());
		if !self.net.blocks(dst) && !filtered {
			let _ = self.peer.send((transmit.contents.to_vec(), dst));
		}
		Poll::Ready(Ok(()))
	}

	fn pin(&self, remote: SocketAddr) -> crate::ice::Pin {
		self.net.pins.lock().unwrap().push(remote);
		Box::new(Pinned(self.net.clone(), remote))
	}
}

impl Feed for Port {
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Fed>> {
		self.inbox.lock().unwrap().poll_recv(&mut waiter.context())
	}
}

/// A str0m offerer on two host candidates, driven by hand so each datagram leaves from
/// the candidate str0m chose.
struct Peer {
	rtc: Rtc,
	timeout: Instant,
	inbox: UnboundedReceiver<Wire>,
	/// Into the mux's feed; dropping it ends the feed.
	server: Option<UnboundedSender<Fed>>,
	net: Net,
	/// When the session's last frame arrived.
	heard: Option<Instant>,
}

impl Peer {
	/// Send `data` to the mux from `src`.
	fn send(&self, data: Bytes, src: SocketAddr) {
		self.send_to(data, src, SHARED.ip());
	}

	/// The same to `ip` of the server's host.
	fn send_to(&self, data: Bytes, src: SocketAddr, ip: IpAddr) {
		if let Some(server) = &self.server {
			let _ = server.send((data, src, Some(ip)));
		}
	}

	/// Take a datagram the session sent to `dst`, after what the network adds.
	fn receive(&mut self, data: &[u8], dst: SocketAddr) {
		if self.net.adds(Extra::Answers)
			&& let Ok(check) = StunMessage::parse(data)
			&& check.is_binding_request()
		{
			let mut stray = vec![0; 256];
			let len = StunMessage::binding_reply(check.trans_id(), SHARED)
				.to_bytes(Some(b"another password"), &mut stray, |key, parts| {
					rind_str0m::default_provider().sha1_hmac_provider.sha1_hmac(key, parts)
				})
				.unwrap();
			stray.truncate(len);
			self.send(stray.into(), dst);
		}
		let receive = Receive::new(Protocol::Udp, SHARED, dst, data).unwrap();
		self.handle(Input::Receive(Instant::now().into_std(), receive));
	}

	fn handle(&mut self, input: Input<'_>) {
		self.rtc.handle_input(input).unwrap();
		loop {
			match self.rtc.poll_output().unwrap() {
				Output::Timeout(timeout) => break self.timeout = Instant::from_std(timeout),
				Output::Transmit(transmit) if !self.net.blocks(transmit.source) => {
					let data = Bytes::from(transmit.contents.to_vec());
					self.send(data.clone(), transmit.source);
					let request = StunMessage::parse(&data).is_ok_and(|message| message.is_binding_request());
					if request && self.net.adds(Extra::Repeats) {
						for port in 1..=MAX_ADDRS as u16 {
							self.send(data.clone(), SocketAddr::from(([203, 0, 113, 1], port)));
						}
						self.send_to(data, transmit.source, OTHER);
					} else if request && self.net.adds(Extra::Spread) {
						for i in 0..MAX_CANDIDATES as u32 * 2 {
							let src = SocketAddr::from((std::net::Ipv4Addr::from(0x0b00_0000 + i), 5000));
							self.send(data.clone(), src);
						}
					}
				}
				Output::Event(Event::MediaData(_)) => self.heard = Some(Instant::now()),
				Output::Transmit(_) | Output::Event(_) => {}
			}
		}
	}
}

/// A fed mux with one session whose peer offered `PREFERRED` then `FALLBACK`.
struct Harness {
	mux: Mux,
	session: Agent,
	registration: Registration,
	mid: Mid,
	peer: Peer,
	net: Net,
	/// The session's own ICE credentials, to build a request a peer addresses to it.
	creds: IceCreds,
}

impl Harness {
	fn new() -> Self {
		Self::with(crate::session::rtc_config(), None)
	}

	/// The same with a session that runs ICE-lite, as every one a server accepts does.
	fn lite(blocked: impl IntoIterator<Item = SocketAddr>) -> Self {
		Self::build(crate::session::rtc_config(), blocked, true)
	}

	/// The same with a peer that runs `config` behind a network that starts out dropping `blocked`.
	fn with(config: str0m::RtcConfig, blocked: Option<SocketAddr>) -> Self {
		Self::build(config, blocked, false)
	}

	fn build(config: str0m::RtcConfig, blocked: impl IntoIterator<Item = SocketAddr>, lite: bool) -> Self {
		let net = Net::default();
		net.blocked.lock().unwrap().extend(blocked);
		let (server, inbox) = unbounded_channel();
		let (to_peer, peer_inbox) = unbounded_channel();
		let port = Arc::new(Port {
			net: net.clone(),
			inbox: Mutex::new(inbox),
			peer: to_peer,
		});
		let mux = Mux::fed(port, SHARED, &[]).unwrap();
		assert!(net.registry.set(mux.registry.clone()).is_ok());
		assert_eq!(mux.candidates(), [SHARED]);
		// The username [`tests::binding_request`] signs as, so ICE accepts one from any address.
		let peer = IceCreds {
			ufrag: "peer".to_string(),
			..IceCreds::new()
		};
		let (creds, inbound, registration) = mux.register(Some(peer.pass.clone()), None).unwrap();

		let now = Instant::now().into_std();
		let stored = creds.clone();
		let mut answerer = crate::session::rtc_config()
			.set_ice_lite(lite)
			.set_local_ice_credentials(creds)
			.build(now);
		answerer.add_local_candidate(Candidate::host(SHARED, "udp").unwrap());
		// The gateway learns its peer's ICE password from the offer; a real session always has it.
		let peer_pass = peer.pass.clone();
		let mut offerer = config.set_local_ice_credentials(peer).build(now);
		for local in [PREFERRED, FALLBACK] {
			offerer.add_local_candidate(Candidate::host(local, "udp").unwrap());
		}
		let mut api = offerer.sdp_api();
		let mid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
		let (offer, pending) = api.apply().unwrap();
		let answer = answerer.sdp_api().accept_offer(offer).unwrap();
		offerer.sdp_api().accept_answer(pending, answer).unwrap();

		let socket = Socket::new(mux.socket(), mux.candidates().to_vec(), inbound).unwrap();
		let mut session = Agent::new(answerer, socket).unwrap();
		match lite {
			true => session.set_ice_lite(peer_pass),
			false => session.set_peer_password(Some(peer_pass)),
		}
		let mut peer = Peer {
			rtc: offerer,
			timeout: Instant::now(),
			inbox: peer_inbox,
			server: Some(server),
			net: net.clone(),
			heard: None,
		};
		peer.handle(Input::Timeout(now));
		Self {
			mux,
			session,
			registration,
			mid,
			peer,
			net,
			creds: stored,
		}
	}

	/// The ufrag of the session that holds `addr`.
	fn holder(&self, addr: SocketAddr) -> Option<String> {
		let registry = self.mux.registry.lock().unwrap();
		registry.by_addr.get(&addr).map(|hold| hold.holder().ufrag.clone())
	}

	fn holds(&self, addr: SocketAddr) -> bool {
		self.holder(addr).as_ref() == Some(&self.registration.ufrag)
	}

	fn connected(&self) -> bool {
		self.session.rtc().is_connected() && self.peer.rtc.is_connected()
	}

	async fn until(&mut self, done: impl Fn(&Self) -> bool) {
		self.within(Duration::from_secs(10), done).await;
	}

	/// Drive both ends for `time`, throughout which the session has to hold the address it sends to
	/// and its frames, one every 20 ms, have to arrive.
	async fn run(&mut self, time: Duration) {
		self.until(|fed| fed.peer.heard.is_some()).await;
		let end = Instant::now().saturating_add(time);
		self.within(time + Duration::from_secs(1), |fed| {
			let selected = fed.session.pinned().expect("ICE selected a pair");
			assert!(fed.holds(selected), "the session lost its peer's address");
			let heard = fed.peer.heard.expect("frames arrive");
			assert!(heard.elapsed() < Duration::from_secs(1), "the session's frames stopped");
			Instant::now() >= end
		})
		.await;
	}

	/// Drive both ends until `done`, the session sending a frame every 20 ms once
	/// connected, since only DTLS and media reveal the pair it sends on.
	async fn within(&mut self, limit: Duration, done: impl Fn(&Self) -> bool) {
		let run = async {
			let mut frames = 0;
			let mut tick = kio::clock::interval(Duration::from_millis(20));
			while !done(self) {
				tokio::select! {
					event = self.session.drive() => { event.unwrap(); }
					Some((data, dst)) = self.peer.inbox.recv() => self.peer.receive(&data, dst),
					_ = kio::clock::sleep_until(self.peer.timeout) => {
						self.peer.handle(Input::Timeout(Instant::now().into_std()));
					}
					_ = tick.tick(), if self.session.rtc().is_connected() => {
						let mut rtc = self.session.rtc_mut();
						let writer = rtc.writer(self.mid).unwrap();
						let pt = writer.payload_params().next().unwrap().pt();
						let time = MediaTime::new(960 * frames, Frequency::FORTY_EIGHT_KHZ);
						writer.write(pt, Instant::now().into_std(), time, vec![0xfc, 0xff, 0xfe]).unwrap();
						frames += 1;
					}
				}
			}
		};
		kio::clock::timeout(limit, run)
			.await
			.expect("the fed session got there");
	}
}

/// A fed session completes ICE and DTLS through the shared port, pins the remote its
/// ICE selected, moves the pin when ICE moves to a better pair, and releases it on close.
#[tokio::test(start_paused = true)]
async fn a_fed_session_pins_the_pair_ice_selected() {
	pins_the_pair(Harness::new()).await;
}

/// The same for one that runs ICE-lite.
#[tokio::test(start_paused = true)]
async fn a_lite_session_pins_the_pair_ice_selected() {
	pins_the_pair(Harness::lite(None)).await;
}

async fn pins_the_pair(mut fed: Harness) {
	fed.net.block(PREFERRED);
	fed.until(|fed| fed.connected() && fed.session.pinned().is_some()).await;
	assert_eq!(fed.net.pins(), [FALLBACK], "the only reachable pair was not pinned");

	// The preferred candidate comes up: the peer, controlling, nominates it.
	fed.net.unblock();
	fed.until(|fed| fed.session.pinned() == Some(PREFERRED)).await;
	assert_eq!(fed.net.pins(), [PREFERRED], "the pair ICE left stayed pinned");

	let Harness {
		session, registration, ..
	} = fed;
	drop((session, registration));
	assert!(fed.net.pins().is_empty(), "the closed session kept its pin");
}

/// A connected session follows its peer to an address another session signed a request from
/// first.
#[tokio::test(start_paused = true)]
async fn a_session_takes_a_better_pair_held_on_a_request() {
	takes_a_better_pair(Harness::with(crate::session::rtc_config(), Some(PREFERRED))).await;
	takes_a_better_pair(Harness::lite(Some(PREFERRED))).await;
}

async fn takes_a_better_pair(mut fed: Harness) {
	fed.until(Harness::connected).await;
	assert!(fed.holds(FALLBACK));

	let (other, mut inbound, registration) = fed.mux.register(None, None).unwrap();
	let request = Bytes::from(tests::binding_request(&other));
	let server = fed.peer.server.as_ref().unwrap();
	server.send((request, PREFERRED, Some(SHARED.ip()))).unwrap();
	inbound.packets.recv().await.unwrap();
	assert_eq!(fed.holder(PREFERRED), Some(registration.ufrag.clone()));

	fed.net.unblock();
	fed.until(|fed| fed.session.pinned() == Some(PREFERRED)).await;
	assert!(fed.holds(PREFERRED), "the request kept the address");
	assert!(inbound.packets.try_recv().is_err(), "the other session got a datagram");
}

/// An ICE-lite peer never sends a request, so only its answers can give its session an address.
#[tokio::test(start_paused = true)]
async fn an_ice_lite_peer_connects() {
	let mut fed = Harness::with(crate::session::rtc_config().set_ice_lite(true), None);
	fed.until(Harness::connected).await;
}

/// An answer that the peer did not sign leaves the check open. The peer's own answer still
/// counts, for a new session and for one whose consent depends on it, also where
/// the answer is all that can prove the peer.
#[tokio::test(start_paused = true)]
async fn a_badly_signed_answer_uses_up_no_check() {
	for lite in [false, true] {
		let mut fed = Harness::with(crate::session::rtc_config().set_ice_lite(lite), None);
		*fed.net.extra.lock().unwrap() = Some(Extra::Answers);
		fed.until(|fed| fed.connected() && fed.session.pinned().is_some()).await;
		// ICE gives a peer up after about 20 s without an answer.
		fed.run(Duration::from_secs(40)).await;
	}
}

/// A peer's request, repeated from more addresses than a session keeps, neither costs the peer
/// the address it proved nor changes which local IP its session sends from.
#[tokio::test(start_paused = true)]
async fn a_repeated_request_evicts_no_proved_address() {
	for new in [Harness::new, || Harness::lite(None)] {
		let mut fed = new();
		fed.net.nat.store(true, Relaxed);
		fed.until(|fed| fed.connected() && fed.session.pinned().is_some()).await;
		*fed.net.extra.lock().unwrap() = Some(Extra::Repeats);
		fed.run(Duration::from_secs(40)).await;
	}
}

/// A peer's request, repeated from more sources than ICE holds ([`MAX_CANDIDATES`]), neither drops
/// its session nor moves the pair it is on.
#[tokio::test(start_paused = true)]
async fn a_request_from_more_sources_than_ice_holds_keeps_the_session() {
	for new in [Harness::new, || Harness::lite(None)] {
		let mut fed = new();
		fed.until(|fed| fed.connected() && fed.session.pinned().is_some()).await;
		*fed.net.extra.lock().unwrap() = Some(Extra::Spread);
		fed.run(Duration::from_secs(40)).await;
	}
}

/// An ICE-lite session contacts no address its peer offered until a request comes from there. Then
/// it answers each datagram with at most one, whoever sent it, until a check is answered.
#[tokio::test(start_paused = true)]
async fn a_lite_session_sends_nothing_unprompted() {
	// Nothing the peer sends from either offered address arrives.
	let mut fed = Harness::lite([PREFERRED, FALLBACK]);
	let server = fed.peer.server.clone().unwrap();
	let _ = kio::clock::timeout(Duration::from_secs(10), async {
		while fed.session.drive().await.is_ok() {}
	})
	.await;
	assert!(
		fed.net.sent_to.lock().unwrap().is_empty(),
		"an offered address was contacted"
	);

	let victim = SocketAddr::from(([203, 0, 113, 9], 53));
	for sent in 1..=5 {
		let request = Bytes::from(nomination(&fed.creds));
		server.send((request, victim, Some(SHARED.ip()))).unwrap();
		let _ = kio::clock::timeout(Duration::from_secs(1), async {
			while fed.session.drive().await.is_ok() {}
		})
		.await;
		assert_eq!(*fed.net.sent_to.lock().unwrap(), HashMap::from([(victim, sent)]));
	}
	assert!(
		!*fed.session.connected().read(),
		"a forged source connected the session"
	);
}

/// A peer that connected cannot point its session's media at an address that never answers, by
/// nominating it with a forged source.
#[tokio::test(start_paused = true)]
async fn a_forged_nomination_redirects_no_media() {
	let mut fed = Harness::lite(None);
	fed.until(|fed| fed.connected() && fed.session.pinned().is_some()).await;
	let selected = fed.session.pinned();
	let victim = SocketAddr::from(([203, 0, 113, 9], 53));
	for _ in 0..40 {
		fed.peer.send(nomination(&fed.creds).into(), victim);
		fed.run(Duration::from_millis(500)).await;
	}
	assert_eq!(fed.session.pinned(), selected);
	assert!(!fed.net.media_to.lock().unwrap().contains(&victim));
}

/// Signed requests prove the peer's credentials but not their source address. A flood of them
/// before ICE connects must not consume the source budget needed by the real peer or its NAT move.
#[tokio::test(start_paused = true)]
async fn unproved_sources_before_connect_do_not_consume_ice_candidates() {
	// Keep both real candidates off the feed until every unproved request was processed.
	let mut fed = Harness::lite([PREFERRED, FALLBACK]);
	let request = Bytes::from(tests::binding_request(&fed.creds));
	for i in 0..=MAX_CANDIDATES as u32 {
		let src = SocketAddr::from((std::net::Ipv4Addr::from(0x0b00_0000 + i), 5000));
		fed.peer.send(request.clone(), src);
		// Discard the check instead of letting the actual peer answer it.
		loop {
			tokio::select! {
				event = fed.session.drive() => { event.unwrap(); }
				check = fed.peer.inbox.recv() => {
					assert_eq!(check.unwrap().1, src);
					break;
				}
			}
		}
	}

	fed.net.unblock();
	pins_the_pair(fed).await;
}

/// A request that nominates the pair it is on with the highest priority, for the session holding
/// `creds`.
fn nomination(creds: &IceCreds) -> Vec<u8> {
	let username = format!("{}:peer", creds.ufrag);
	let request = StunMessage::binding_request(&username, TransId::new(), true, u64::MAX, u32::MAX >> 1, true);
	let mut buf = vec![0; 1024];
	let len = request
		.to_bytes(Some(creds.pass.as_bytes()), &mut buf, |key, parts| {
			rind_str0m::default_provider().sha1_hmac_provider.sha1_hmac(key, parts)
		})
		.unwrap();
	buf.truncate(len);
	buf
}

/// Whether a session whose peer has gone quiet on both addresses it proved sends anything but STUN
/// to one of `requests` others, which send requests and never answer a check.
async fn non_stun_reaches_an_unanswered_address(requests: usize) -> bool {
	let mut fed = Harness::with(crate::session::rtc_config(), Some(PREFERRED));
	// Connect on FALLBACK, then let PREFERRED come up so the peer, controlling, moves to it.
	fed.until(|fed| fed.connected() && fed.session.pinned() == Some(FALLBACK))
		.await;
	fed.net.unblock();
	fed.until(|fed| fed.session.pinned() == Some(PREFERRED)).await;

	fed.net.block(FALLBACK);
	fed.net.block(PREFERRED);

	let sources: Vec<SocketAddr> = (1..=requests as u32)
		.map(|i| SocketAddr::from((std::net::Ipv4Addr::from(0x0b00_0000 + i), 5000)))
		.collect();
	let server = fed.peer.server.as_ref().unwrap().clone();

	// Drive past PREFERRED losing consent (~21 s at str0m's defaults), with a frame every 20 ms.
	let run = async {
		let mut frames = 0u64;
		let mut tick = kio::clock::interval(Duration::from_millis(20));
		let mut probe = kio::clock::interval(Duration::from_secs(3));
		loop {
			tokio::select! {
				event = fed.session.drive() => if event.is_err() { break },
				_ = probe.tick() => {
					for &src in &sources {
						let request = Bytes::from(tests::binding_request(&fed.creds));
						let _ = server.send((request, src, Some(SHARED.ip())));
					}
				}
				_ = tick.tick(), if fed.session.rtc().is_connected() => {
					let mut rtc = fed.session.rtc_mut();
					let writer = rtc.writer(fed.mid).unwrap();
					let pt = writer.payload_params().next().unwrap().pt();
					let time = MediaTime::new(960 * frames, Frequency::FORTY_EIGHT_KHZ);
					writer.write(pt, Instant::now().into_std(), time, vec![0xfc, 0xff, 0xfe]).unwrap();
					frames += 1;
				}
			}
		}
	};
	let _ = kio::clock::timeout(Duration::from_secs(28), run).await;

	let media_to = fed.net.media_to.lock().unwrap();
	media_to
		.iter()
		.any(|addr| matches!(addr.ip(), IpAddr::V4(v4) if v4.octets()[0] == 11))
}

/// Nothing but STUN reaches an address until it answers a check sent to that address, below the cap
/// and past it.
#[tokio::test(start_paused = true)]
async fn nothing_but_stun_reaches_an_unanswered_address() {
	assert!(
		!non_stun_reaches_an_unanswered_address(8).await,
		"a source below the cap received non-STUN without answering a check"
	);
	assert!(
		!non_stun_reaches_an_unanswered_address(MAX_CANDIDATES).await,
		"a source past the cap received non-STUN without answering a check"
	);
}

/// A NAT gives a session's peer the port that a newer session's peer left. The session gets it once
/// the newer one's peer has not answered there for [`CONSENT`], although the newer one lives on.
#[tokio::test(start_paused = true)]
async fn a_session_gets_the_address_a_newer_ones_peer_left() {
	let mut fed = Harness::with(crate::session::rtc_config(), Some(PREFERRED));
	fed.until(|fed| fed.connected() && fed.session.pinned().is_some()).await;

	let password = "the newer session's password";
	let (_, mut inbound, registration) = fed.mux.register(Some(password.into()), None).unwrap();
	let id = TransId::new();
	inbound.route.as_ref().unwrap().check(id, PREFERRED);
	fed.peer.send(tests::binding_reply(id, password).into(), PREFERRED);
	inbound.packets.recv().await.unwrap();
	assert_eq!(fed.holder(PREFERRED), Some(registration.ufrag.clone()));

	fed.net.unblock();
	fed.until(|fed| fed.session.pinned() == Some(PREFERRED)).await;
	let limit = CONSENT + Duration::from_secs(5);
	fed.within(limit, |fed| fed.holds(PREFERRED)).await;
	while inbound.packets.try_recv().is_ok() {}
	fed.run(Duration::from_secs(40)).await;
	assert!(
		inbound.packets.try_recv().is_err(),
		"the newer session still got a datagram"
	);
}

/// A feed that ends closes its live sessions, releasing their pins, and refuses new ones.
#[tokio::test(start_paused = true)]
async fn an_ended_feed_closes_every_session() {
	let mut fed = Harness::new();
	fed.until(|fed| fed.session.rtc().is_connected() && fed.session.pinned().is_some())
		.await;

	fed.peer.server = None;
	let ended = kio::clock::timeout(Duration::from_secs(10), async {
		loop {
			if let Err(err) = fed.session.drive().await {
				break err;
			}
		}
	})
	.await
	.expect("the session outlived its feed");
	assert!(matches!(ended, crate::ice::Error::Rtc(_)), "{ended:?}");
	assert!(fed.net.pins().is_empty(), "the closed session kept its pin");
	assert!(fed.mux.register(None, None).is_err(), "an ended feed took a session");
}
