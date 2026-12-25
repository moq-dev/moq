use std::sync::Arc;
use tokio::net::UdpSocket;

use super::*;

#[test]
fn pick_local_matches_address_family() {
	let v4: SocketAddr = "1.2.3.4:5000".parse().unwrap();
	let v6: SocketAddr = "[2001:db8::1]:5000".parse().unwrap();
	let locals = vec![v4, v6];
	assert_eq!(pick_local(&locals, "9.9.9.9:1".parse().unwrap()), v4);
	assert_eq!(pick_local(&locals, "[2001:db8::2]:1".parse().unwrap()), v6);
	// No same-family candidate falls back to the first.
	assert_eq!(pick_local(&[v4], "[2001:db8::2]:1".parse().unwrap()), v4);
}

/// An agent on a fresh socket, which tokio reports unwritable until the runtime
/// polls it, so every send waits in the outbox until the test yields.
fn unpolled(policy: kuic_sock::DialPolicy) -> Agent {
	let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	socket.set_nonblocking(true).unwrap();
	let socket = Arc::new(UdpSocket::from_std(socket).unwrap());
	let local = socket.local_addr().unwrap();
	let mut socket = Socket::new(socket.clone(), vec![local], crate::ice::reader(socket)).unwrap();
	socket.policy = policy;
	Agent::new(crate::session::rtc_config().build(Instant::now().into_std()), socket).unwrap()
}

#[tokio::test]
async fn outbox_is_bounded() {
	let mut agent = unpolled(Default::default());
	let dst = agent.socket.locals()[0];
	for _ in 0..crate::ice::INBOX + 10 {
		agent.send(&[1; 100], dst, None);
	}
	assert_eq!(agent.driver.outbox.len(), crate::ice::INBOX);
}

/// `message` as sent, signed with `password`.
fn sign(message: StunMessage<'_>, password: &str) -> Vec<u8> {
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let mut buf = vec![0; 1024];
	let len = message
		.to_bytes(Some(password.as_bytes()), &mut buf, |key, parts| {
			hmac.sha1_hmac(key, parts)
		})
		.unwrap();
	buf.truncate(len);
	buf
}

/// A session on a socket of its own learns addresses up to the cap, as one on a shared port does.
#[tokio::test]
async fn a_session_on_its_own_socket_learns_addresses_up_to_the_cap() {
	use str0m::ice::TransId;

	let mut agent = unpolled(Default::default());
	let creds = agent.rtc.direct_api().local_ice_credentials();
	let username = format!("{}:peer", creds.ufrag);
	for i in 0..crate::ice::MAX_CANDIDATES as u32 * 2 {
		let src = SocketAddr::from((std::net::Ipv4Addr::from(0x0b00_0000 + i), 5000));
		let request = StunMessage::binding_request(&username, TransId::new(), true, 0, 1, false);
		agent.receive(Packet::new(sign(request, &creds.pass), src));
	}
	assert_eq!(agent.sources.len(), crate::ice::MAX_CANDIDATES);
}

/// Only a verified binding request takes a candidate slot, however many sources send anything else.
#[tokio::test]
async fn unverified_datagrams_take_no_candidate_slot() {
	let mut agent = unpolled(Default::default());
	for i in 0..crate::ice::MAX_CANDIDATES as u32 * 2 {
		let src = SocketAddr::from((std::net::Ipv4Addr::from(0x0b00_0000 + i), 5000));
		agent.receive(Packet {
			data: vec![0xff; 64],
			src,
			dst_ip: None,
			signed: false,
			copy: false,
		});
	}
	assert_eq!(agent.sources.len(), 0, "unverified datagrams took candidate slots");
}

/// A peer that answers but never sends: DTLS gives up on its handshake before ICE
/// connects, which reports as ICE never connecting rather than a DTLS failure.
#[tokio::test(start_paused = true)]
async fn a_handshake_giving_up_before_ice_connects_is_a_timeout() {
	let mut offerer = crate::session::rtc_config().build(Instant::now().into_std());
	let mut api = offerer.sdp_api();
	api.add_media(
		str0m::media::MediaKind::Audio,
		str0m::media::Direction::SendOnly,
		None,
		None,
		None,
	);
	let (offer, pending) = api.apply().unwrap();
	let answer = crate::session::rtc_config()
		.build(Instant::now().into_std())
		.sdp_api()
		.accept_offer(offer)
		.unwrap();
	offerer.sdp_api().accept_answer(pending, answer).unwrap();

	let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let local = socket.local_addr().unwrap();
	let socket = Socket::new(socket.clone(), vec![local], crate::ice::reader(socket)).unwrap();
	let mut agent = Agent::new(offerer, socket).unwrap();
	// Hold the deadline past the handshake's retransmissions, so DTLS
	// deterministically gives up first.
	let held = Instant::now().saturating_add(Duration::from_secs(3600));
	agent.driver.phase = Phase::Establishing {
		started: held,
		closing: false,
	};

	let err = loop {
		match agent.next().await {
			Ok(_) => continue,
			Err(err) => break err,
		}
	};
	assert!(matches!(err, Error::Timeout), "{err:?}");
	assert!(Instant::now() < held, "the deadline fired, not DTLS");
	// The reason sticks: driving the agent again reports it again.
	let again = agent.next().await;
	assert!(matches!(again, Err(Error::Timeout)), "{again:?}");
}

/// Facing an ICE-lite offerer, which never sends a check, the answerer checks the
/// offer's candidate on its own.
#[tokio::test]
async fn an_ice_lite_offerers_candidate_is_checked_unprompted() {
	let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let now = Instant::now().into_std();
	let mut offerer = crate::session::rtc_config().set_ice_lite(true).build(now);
	offerer.add_local_candidate(str0m::Candidate::host(peer.local_addr().unwrap(), "udp").unwrap());
	let mut api = offerer.sdp_api();
	api.add_media(
		str0m::media::MediaKind::Audio,
		str0m::media::Direction::SendOnly,
		None,
		None,
		None,
	);
	let (offer, _) = api.apply().unwrap();
	// An offerer taking the DTLS client role, with no SSRCs declared, leaves the
	// answerer no DTLS or media timer that would start ICE's clock instead.
	let offer: String = offer
		.to_sdp_string()
		.replace("a=setup:actpass", "a=setup:active")
		.split_inclusive("\r\n")
		.filter(|line| !line.starts_with("a=ssrc"))
		.collect();
	let offer = str0m::change::SdpOffer::from_sdp_string(&offer).unwrap();

	let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let local = socket.local_addr().unwrap();
	let mut answerer = crate::session::rtc_config().build(now);
	answerer.add_local_candidate(str0m::Candidate::host(local, "udp").unwrap());
	answerer.sdp_api().accept_offer(offer).unwrap();
	let socket = Socket::new(socket.clone(), vec![local], crate::ice::reader(socket)).unwrap();
	let mut agent = Agent::new(answerer, socket).unwrap();

	let mut buf = [0u8; 1500];
	tokio::select! {
		received = peer.recv_from(&mut buf) => {
			let (len, src) = received.unwrap();
			assert_eq!(src, local);
			// A STUN Binding request.
			assert!(len >= 20 && buf[..2] == [0x00, 0x01], "{:?}", &buf[..len]);
		}
		err = async { loop { if let Err(err) = agent.next().await { break err } } } => {
			panic!("the agent ended without a check: {err:?}");
		}
	}
}

async fn connected(peer: str0m::RtcConfig) -> (Agent, Agent, str0m::media::Mid) {
	use str0m::media::{Direction, MediaKind};
	kio::clock::host_time();
	let now = Instant::now().into_std();
	let mut sender = crate::session::rtc_config().build(now);
	let mut receiver = peer.build(now);
	// Candidates go into the SDP, so bind before the exchange.
	let sender_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let receiver_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	for (rtc, socket) in [(&mut sender, &sender_socket), (&mut receiver, &receiver_socket)] {
		let local = socket.local_addr().unwrap();
		rtc.add_local_candidate(str0m::Candidate::host(local, "udp").unwrap());
	}
	let mut api = sender.sdp_api();
	let mid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
	let (offer, pending) = api.apply().unwrap();
	let answer = receiver.sdp_api().accept_offer(offer).unwrap();
	sender.sdp_api().accept_answer(pending, answer).unwrap();
	let agent = |rtc, socket: Arc<UdpSocket>| {
		let local = socket.local_addr().unwrap();
		Agent::new(
			rtc,
			Socket::new(socket.clone(), vec![local], crate::ice::reader(socket)).unwrap(),
		)
		.unwrap()
	};
	let mut sender = agent(sender, sender_socket);
	let mut receiver = agent(receiver, receiver_socket);

	while !(sender.rtc().is_connected() && receiver.rtc().is_connected()) {
		tokio::select! {
			event = sender.next() => { event.unwrap(); }
			event = receiver.next() => { event.unwrap(); }
		}
	}

	(sender, receiver, mid)
}

#[tokio::test]
async fn negotiates_dtls_with_the_peer() {
	use str0m::crypto::dtls::{DtlsVersion, ProtocolVersion};
	for (version, expected) in [
		(DtlsVersion::Auto, ProtocolVersion::DTLS1_3),
		(DtlsVersion::Dtls12, ProtocolVersion::DTLS1_2),
	] {
		let (mut sender, mut receiver, _) = connected(crate::session::rtc_config().set_dtls_version(version)).await;
		for agent in [&mut sender, &mut receiver] {
			assert_eq!(agent.rtc_mut().direct_api().dtls_protocol_version(), Some(expected));
		}
	}
}

/// A close sends every frame written before it: str0m packetizes a frame only on a
/// timeout, so closing at once would drop what it still queued.
#[tokio::test]
async fn a_close_sends_what_was_written_first() {
	use str0m::media::{Frequency, MediaTime};
	const FRAMES: u64 = 50;

	let (mut sender, mut receiver, mid) = connected(crate::session::rtc_config()).await;
	let now = Instant::now().into_std();
	// Every frame written back to back, each through its own guard, which drains it as
	// str0m requires before the next write, then the close.
	let pt = (sender.rtc_mut().writer(mid).unwrap().payload_params().next().unwrap()).pt();
	for n in 0..FRAMES {
		let time = MediaTime::new(960 * n, Frequency::FORTY_EIGHT_KHZ);
		(sender.rtc_mut().writer(mid).unwrap())
			.write(pt, now, time, vec![0xfc, n as u8])
			.unwrap();
	}
	sender.close();

	let mut received = 0;
	let mut sending = true;
	loop {
		tokio::select! {
			event = sender.next(), if sending => match event {
				Ok(_) => {}
				Err(Error::Closed) => sending = false,
				Err(err) => panic!("the sender failed: {err:?}"),
			},
			event = receiver.next() => match event {
				Ok(Event::MediaData(_)) => received += 1,
				Ok(_) => {}
				// The sender's close_notify ends the receiver.
				Err(Error::Closed) => break,
				Err(err) => panic!("the receiver failed: {err:?}"),
			},
		}
	}
	assert_eq!(received, FRAMES, "frames written before the close were lost");
}

#[test]
fn mapped_addresses_round_trip() {
	let v4: SocketAddr = "1.2.3.4:5000".parse().unwrap();
	let mapped = to_family(v4, true);
	assert_eq!(mapped, "[::ffff:1.2.3.4]:5000".parse().unwrap());
	assert_eq!(canonical(mapped), v4);
	assert_eq!(to_family(v4, false), v4);
}

/// Every verified answer reaches str0m naming the local candidate's own address, which str0m holds
/// already.
#[tokio::test]
async fn a_verified_answer_is_rebuilt_with_the_local_address() {
	use str0m::ice::TransId;

	const PASSWORD: &str = "the-peers-ice-password";
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;

	let mut agent = unpolled(Default::default());
	agent.set_peer_password(Some(PASSWORD.to_string()));
	let local: SocketAddr = "192.0.2.1:4000".parse().unwrap();

	// The address the peer's answer states never reaches str0m.
	let claimed: SocketAddr = "203.0.113.9:9999".parse().unwrap();
	let id = TransId::new();
	let answer = sign(StunMessage::binding_reply(id, claimed), PASSWORD);
	let rebuilt = agent.complete(&answer, local).expect("a verified answer is rebuilt");
	let message = StunMessage::parse(&rebuilt).unwrap();
	assert_eq!(message.trans_id(), id, "the same check");
	assert_eq!(
		message.mapped_address(),
		Some(local),
		"str0m sees the local address, not the peer's"
	);
	assert!(
		message.verify(PASSWORD.as_bytes(), |key, parts| hmac.sha1_hmac(key, parts)),
		"re-signed so str0m accepts it"
	);

	// An answer signed with another password is left untouched: str0m rejects it.
	let stranger = sign(StunMessage::binding_reply(TransId::new(), claimed), "someone-else");
	assert!(agent.complete(&stranger, local).is_none());

	// A binding request is not an answer and is not rewritten.
	let request = sign(
		StunMessage::binding_request("a:b", TransId::new(), true, 0, 1, false),
		PASSWORD,
	);
	assert!(agent.complete(&request, local).is_none());
}

/// An answer reaches and counts on the agent that sent the check. DTLS reaches both the
/// holder and a session that proved the address during a re-offer, and counts on the holder.
#[tokio::test]
async fn a_shared_datagram_counts_once() {
	use moq_net::stats;
	use str0m::ice::TransId;

	let server = crate::Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let mux = server.mux();
	let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let addr = peer.local_addr().unwrap();
	let registry = stats::Registry::new(stats::Config::new());
	let register = |label: &'static str| {
		let (creds, inbound, registration) = mux.register(Some("pass".into())).unwrap();
		let stats = registry
			.tier(stats::Tier::new(moq_net::Path::from_static(label)))
			.session(stats::SessionInfo::new(moq_net::Path::empty()));
		let socket = Socket::new(mux.socket(), mux.candidates().to_vec(), inbound)
			.unwrap()
			.with_stats(&stats);
		let rtc = crate::session::rtc_config()
			.set_local_ice_credentials(creds.clone())
			.build(Instant::now().into_std());
		(Agent::new(rtc, socket).unwrap(), creds, registration)
	};
	let (mut holder, first, _a) = register("a");
	let (mut reoffer, second, _b) = register("b");
	let encode = |message: StunMessage<'_>, password: &str| {
		let mut buf = vec![0; 1024];
		let hmac = rind_str0m::default_provider().sha1_hmac_provider;
		let len = message
			.to_bytes(Some(password.as_bytes()), &mut buf, |key, parts| {
				hmac.sha1_hmac(key, parts)
			})
			.unwrap();
		buf.truncate(len);
		buf
	};
	for (agent, creds) in [(&mut holder, &first), (&mut reoffer, &second)] {
		let name = format!("{}:peer", creds.ufrag);
		let request = StunMessage::binding_request(&name, TransId::new(), true, 0, 1, false);
		peer.send_to(&encode(request, &creds.pass), mux.local_addr())
			.await
			.unwrap();
		agent.socket.packets.recv().await.unwrap();
	}

	// A probe with a stale ufrag falls through to the holder of this address.
	let stray = StunMessage::binding_request("stale:peer", TransId::new(), true, 0, 1, false);
	peer.send_to(&encode(stray, "pass"), mux.local_addr()).await.unwrap();
	let packet = holder.socket.packets.recv().await.unwrap();
	holder.receive(packet);

	holder.driver.ice(IceConnectionState::Connected);
	// A Binding Indication keeps the mapping alive without answering a check.
	let indication = str0m::ice::StunMessageBuilder::new()
		.binding()
		.indication()
		.build(TransId::new());
	let keepalive = encode(indication, "pass");
	peer.send_to(&keepalive, mux.local_addr()).await.unwrap();
	let packet = holder.socket.packets.recv().await.unwrap();
	holder.receive(packet);
	assert_eq!(registry.snapshot().sessions()[0].1.wire_rx, keepalive.len() as u64);

	// Each agent's check is answered on its own.
	holder.socket.sender.udp().writable().await.unwrap();
	let (mut check, mut answer) = (Vec::new(), Vec::new());
	for agent in [&mut holder, &mut reoffer] {
		let id = TransId::new();
		let request = StunMessage::binding_request("peer:local", id, true, 0, 1, false);
		check = encode(request, "pass");
		agent.send(&check, addr, None);
		let mut buf = [0; 1024];
		let len = peer.recv(&mut buf).await.unwrap();
		assert_eq!(buf[..len], check);
		answer = encode(StunMessage::binding_reply(id, mux.local_addr()), "pass");
		peer.send_to(&answer, mux.local_addr()).await.unwrap();
		let packet = agent.socket.packets.recv().await.unwrap();
		assert_eq!(packet.data, answer);
		assert!(packet.signed);
		agent.receive(packet);
	}
	// DTLS reaches the new session too, but counts once. It is the next datagram for both, so
	// neither got the other's answer.
	let dtls = [22, 254, 253, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	peer.send_to(&dtls, mux.local_addr()).await.unwrap();
	for agent in [&mut holder, &mut reoffer] {
		let packet = agent.socket.packets.recv().await.unwrap();
		assert_eq!(packet.data, dtls);
		agent.receive(packet);
	}
	drop((holder, reoffer));
	let rows = registry.snapshot().sessions();
	assert_eq!(
		(rows[0].1.wire_tx, rows[0].1.wire_rx),
		(check.len() as u64, (keepalive.len() + answer.len() + dtls.len()) as u64)
	);
	assert_eq!(
		(rows[1].1.wire_tx, rows[1].1.wire_rx),
		(check.len() as u64, answer.len() as u64)
	);
}

impl Agent {
	/// Once the sender stops, a marker from its socket fences every datagram
	/// still in flight on loopback, including any control traffic after media.
	pub(crate) async fn drain_loopback(&mut self, sender: &UdpSocket) {
		sender.send_to(&[], self.socket.locals()[0]).await.unwrap();
		loop {
			let packet = self.socket.packets.recv().await.unwrap();
			if packet.data.is_empty() {
				return;
			}
			self.receive(packet);
		}
	}
}

#[tokio::test]
async fn dial_policy_guards_immediate_and_queued_sends() {
	let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	peer.set_nonblocking(true).unwrap();
	let dst = peer.local_addr().unwrap();
	let mut agent = unpolled(kuic_sock::DialPolicy::public());
	agent.send(&[1], dst, None);
	assert!(agent.driver.outbox.is_empty());
	agent.socket.sender.udp().writable().await.unwrap();
	agent.send(&[2], dst, None);
	assert_eq!(
		peer.recv_from(&mut [0]).unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
}

/// A socket whose next receive fails: connected to a closed loopback port, it hears
/// the ICMP port unreachable for its one send as `ECONNREFUSED` (Linux reports it only
/// on a connected socket, and doesn't rate limit it on loopback).
#[cfg(target_os = "linux")]
async fn refused() -> Arc<UdpSocket> {
	let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
	let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	socket.connect(closed).await.unwrap();
	socket.send(&[0]).await.unwrap();
	Arc::new(socket)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_socket_ends_the_agent_with_its_error() {
	let udp = refused().await;
	let local = udp.local_addr().unwrap();
	let socket = Socket::new(udp.clone(), vec![local], crate::ice::reader(udp)).unwrap();
	let mut agent = Agent::new(crate::session::rtc_config().build(Instant::now().into_std()), socket).unwrap();

	let err = loop {
		match agent.next().await {
			Ok(_) => continue,
			Err(err) => break err,
		}
	};
	let Error::Socket(SocketError(io)) = &err else {
		panic!("expected the socket's error, got {err:?}");
	};
	assert_eq!(io.kind(), std::io::ErrorKind::ConnectionRefused, "{io}");
	assert!(io.raw_os_error().is_some(), "{io}");
	// The reason sticks.
	let again = agent.next().await;
	assert!(matches!(again, Err(Error::Socket(_))), "{again:?}");
}

/// A socket error queued behind a full inbox is the cause even once the establishment
/// deadline has passed: the agent reads what arrived before judging the deadline.
#[tokio::test]
async fn a_queued_socket_error_wins_over_the_establishment_deadline() {
	let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let local = udp.local_addr().unwrap();
	let (tx, packets) = tokio::sync::mpsc::channel(crate::ice::INBOX);
	let (failed, failure) = tokio::sync::oneshot::channel();
	let inbound = crate::ice::Inbound {
		packets,
		route: None,
		failure: Some(failure),
	};
	let socket = Socket::new(udp, vec![local], inbound).unwrap();
	let mut agent = Agent::new(crate::session::rtc_config().build(Instant::now().into_std()), socket).unwrap();
	agent.driver.phase = Phase::Establishing {
		started: Instant::now().checked_sub(ESTABLISH_TIMEOUT).unwrap(),
		closing: false,
	};

	// A full queue of noise, so the error sits behind every slot.
	for _ in 0..crate::ice::INBOX {
		tx.try_send(Packet::new(vec![0xff; 4], "127.0.0.1:9".parse().unwrap()))
			.unwrap();
	}
	failed.send(std::io::Error::from_raw_os_error(111)).unwrap();
	drop(tx);

	let err = loop {
		match agent.next().await {
			Ok(_) => continue,
			Err(err) => break err,
		}
	};
	let Error::Socket(SocketError(io)) = &err else {
		panic!("expected the socket's error, got {err:?}");
	};
	assert_eq!(io.raw_os_error(), Some(111));
}
