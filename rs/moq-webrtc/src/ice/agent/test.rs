use std::sync::Arc;

use str0m::media::{Direction, MediaKind};
use tokio::net::UdpSocket;

use super::*;
use crate::peer::{Net, Offer};

#[test]
#[tracing_test::traced_test]
fn throttles_immediate_and_queued_send_failures_together() {
	let clock = kio::clock::Deadlines::new(Instant::ZERO);
	let _entered = clock.enter();
	let mut driver = Driver::<()>::new(Instant::ZERO);
	let mut failures = crate::ice::SendFailures::default();
	let dst = "127.0.0.1:9000".parse().unwrap();
	let error = || Err(std::io::ErrorKind::Other.into());
	for _ in 0..500 {
		failures.sent(driver.transmit(&[1], dst, None, Poll::Ready(error())));
		failures.sent(driver.transmit(&[2], dst, None, Poll::Pending));
		failures.sent(driver.complete_send(error()));
	}
	failures.sent(driver.transmit(&[3], dst, None, Poll::Pending));
	clock.advance(Instant::ZERO.saturating_add(Duration::from_secs(60)));
	failures.sent(driver.complete_send(error()));
	assert!(driver.outbox.is_empty());
	logs_assert(|lines| {
		let warnings: Vec<_> = lines.iter().filter(|line| line.contains("send failed")).collect();
		assert_eq!(warnings.len(), 2);
		assert!(warnings[0].contains("dst=127.0.0.1:9000 failures=1 suppressed=0"));
		assert!(warnings[1].contains("failures=1001 suppressed=999"));
		Ok(())
	});
}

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

/// A session on a socket of its own learns addresses up to the cap, as one on a shared port does,
/// and only from binding requests signed with its password, however many sources send others.
#[tokio::test]
async fn a_session_on_its_own_socket_learns_addresses_up_to_the_cap() {
	use str0m::ice::TransId;

	let mut agent = unpolled(Default::default());
	let creds = agent.rtc.direct_api().local_ice_credentials();
	let username = format!("{}:peer", creds.ufrag);
	for signed in [false, true] {
		for i in 0..crate::ice::MAX_CANDIDATES as u32 * 2 {
			let src = SocketAddr::from((std::net::Ipv4Addr::from(0x0b00_0000 + i), 5000));
			let request = StunMessage::binding_request(&username, TransId::new(), true, 0, 1, false);
			let password = if signed { &creds.pass } else { "a guess" };
			agent.receive(Packet::new(sign(request, password), src));
		}
		let learned = if signed { crate::ice::MAX_CANDIDATES } else { 0 };
		assert_eq!(agent.sources.len(), learned, "signed {signed}");
	}
}

/// A peer that answers but never sends: DTLS gives up on its handshake before ICE
/// connects, which reports as ICE never connecting rather than a DTLS failure.
#[kio::test]
async fn a_handshake_giving_up_before_ice_connects_is_a_timeout() {
	let net = Net::new().await;
	let audio = [(MediaKind::Audio, Direction::SendOnly)];
	let (offer, sdp) = Offer::new(crate::session::rtc_config(), net.socket(), &audio);
	let answer = crate::session::rtc_config()
		.build(Instant::now().into_std())
		.sdp_api()
		.accept_offer(sdp)
		.unwrap();
	let mut agent = offer.accept(answer);
	// Hold the deadline past the handshake's retransmissions, so DTLS
	// deterministically gives up first.
	let held = Instant::now().saturating_add(Duration::from_secs(3600));
	agent.driver.phase = Phase::Establishing {
		started: held,
		closing: false,
	};

	let err = ended(&mut agent).await;
	assert!(matches!(err, Error::Timeout), "{err:?}");
	assert!(Instant::now() < held, "the deadline fired, not DTLS");
}

/// Why `agent` ends, which driving it again reports again.
async fn ended(agent: &mut Agent) -> Error {
	let err = loop {
		if let Err(err) = agent.next().await {
			break err;
		}
	};
	assert_eq!(agent.next().await.unwrap_err(), err);
	err
}

/// Facing an ICE-lite offerer, which never sends a check, the answerer checks the
/// offer's candidate on its own.
#[kio::test]
async fn an_ice_lite_offerers_candidate_is_checked_unprompted() {
	let net = Net::new().await;
	let peer = net.bind();
	let mut offerer = (crate::session::rtc_config().set_ice_lite(true)).build(Instant::now().into_std());
	offerer.add_local_candidate(str0m::Candidate::host(peer.local_addr(), "udp").unwrap());
	let mut api = offerer.sdp_api();
	api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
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

	let (mut agent, _) = answer(crate::session::rtc_config(), net.socket(), offer);
	let local = agent.socket.locals()[0];
	tokio::select! {
		received = peer.recv() => {
			assert_eq!(received.from, local);
			let message = StunMessage::parse(&received.contents).unwrap();
			assert!(message.is_binding_request());
		}
		err = ended(&mut agent) => panic!("the agent ended without a check: {err:?}"),
	}
}

/// Answer `offer` on `socket`.
fn answer(
	config: str0m::RtcConfig,
	socket: Socket,
	offer: str0m::change::SdpOffer,
) -> (Agent, str0m::change::SdpAnswer) {
	let mut rtc = config.build(Instant::now().into_std());
	rtc.add_local_candidate(str0m::Candidate::host(socket.locals()[0], "udp").unwrap());
	let answer = rtc.sdp_api().accept_offer(offer).unwrap();
	(Agent::new(rtc, socket).unwrap(), answer)
}

/// A sender connected to a receiver that runs `peer`, and the line it sends.
async fn connected(peer: str0m::RtcConfig) -> (Agent, Agent, str0m::media::Mid) {
	let net = Net::new().await;
	let audio = [(MediaKind::Audio, Direction::SendOnly)];
	let (offer, sdp) = Offer::new(crate::session::rtc_config(), net.socket(), &audio);
	let mid = offer.mids[0];
	let (mut receiver, answer) = answer(peer, net.socket(), sdp);
	let mut sender = offer.accept(answer);
	while !(sender.rtc().is_connected() && receiver.rtc().is_connected()) {
		tokio::select! {
			event = sender.next() => { event.unwrap(); }
			event = receiver.next() => { event.unwrap(); }
		}
	}
	(sender, receiver, mid)
}

#[kio::test]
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
#[kio::test]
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
#[kio::test]
async fn a_shared_datagram_counts_once() {
	use moq_net::stats;
	use str0m::ice::TransId;

	let net = Net::new().await;
	let mux = net.server.mux();
	let peer = net.bind();
	let addr = peer.local_addr();
	let send = |data: &[u8]| {
		peer.send(mux.local_addr(), None, data);
	};
	let registry = stats::Registry::new(stats::Config::new());
	let register = |label: &'static str| {
		let (creds, inbound, registration) = mux.register(Some("pass".into()), None).unwrap();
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
	for (agent, creds) in [(&mut holder, &first), (&mut reoffer, &second)] {
		let name = format!("{}:peer", creds.ufrag);
		let request = StunMessage::binding_request(&name, TransId::new(), true, 0, 1, false);
		send(&sign(request, &creds.pass));
		agent.socket.packets.recv().await.unwrap();
	}

	// A probe with a stale ufrag falls through to the holder of this address.
	let stray = StunMessage::binding_request("stale:peer", TransId::new(), true, 0, 1, false);
	send(&sign(stray, "pass"));
	let packet = holder.socket.packets.recv().await.unwrap();
	holder.receive(packet);

	holder.driver.ice(IceConnectionState::Connected);
	// A Binding Indication keeps the mapping alive without answering a check.
	let indication = str0m::ice::StunMessageBuilder::new()
		.binding()
		.indication()
		.build(TransId::new());
	let keepalive = sign(indication, "pass");
	send(&keepalive);
	let packet = holder.socket.packets.recv().await.unwrap();
	holder.receive(packet);
	assert_eq!(registry.snapshot().sessions()[0].1.wire_rx, keepalive.len() as u64);

	// Each agent's check is answered on its own.
	let (mut check, mut answer) = (Vec::new(), Vec::new());
	for agent in [&mut holder, &mut reoffer] {
		let id = TransId::new();
		let request = StunMessage::binding_request("peer:local", id, true, 0, 1, false);
		check = sign(request, "pass");
		agent.send(&check, addr, None);
		assert_eq!(peer.recv().await.contents, check);
		answer = sign(StunMessage::binding_reply(id, mux.local_addr()), "pass");
		send(&answer);
		let packet = agent.socket.packets.recv().await.unwrap();
		assert_eq!(packet.data, answer);
		assert!(packet.signed);
		agent.receive(packet);
	}
	// DTLS reaches the new session too, but counts once. It is the next datagram for both, so
	// neither got the other's answer.
	let dtls = [22, 254, 253, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	send(&dtls);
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

#[cfg(all(feature = "client", feature = "server"))]
impl Agent {
	/// Take in what is still on the way once the gateway stopped sending.
	pub(crate) async fn settle(&mut self) {
		kio::clock::sleep(crate::peer::LATENCY * 2).await;
		self.receive_queued();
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
	let err = std::io::Error::from_raw_os_error(111);
	failed.send(Error::Socket(SocketError(Arc::new(err)))).unwrap();
	drop(tx);

	let err = ended(&mut agent).await;
	let Error::Socket(SocketError(io)) = &err else {
		panic!("expected the socket's error, got {err:?}");
	};
	assert_eq!(io.raw_os_error(), Some(111));
}
