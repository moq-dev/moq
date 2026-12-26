//! An address goes to the session whose peer proves it is there, whatever other sessions sign
//! requests from it.

use super::tests::{binding_reply, binding_request};
use super::*;
use crate::ice::ffmpeg_reply;

const DTLS: &[u8] = &[22, 254, 253];
const RTP: &[u8] = &[128, 111, 0, 1];

fn addr(port: u16) -> SocketAddr {
	([198, 51, 100, 7], port).into()
}

/// A registered session, and the password its peer signs answers with.
struct Session {
	name: &'static str,
	creds: IceCreds,
	password: String,
	inbound: Inbound,
	registration: Registration,
}

impl Session {
	fn new(mux: &Mux, name: &'static str) -> Self {
		let password = format!("{name}'s password");
		let (creds, inbound, registration) = mux.register(Some(password.clone()), None).unwrap();
		Self {
			name,
			creds,
			password,
			inbound,
			registration,
		}
	}

	fn route(&self) -> &Route {
		self.inbound.route.as_ref().unwrap()
	}

	/// Send a check to `dst`.
	fn check(&self, dst: SocketAddr) -> TransId {
		let id = TransId::new();
		self.route().check(id, dst);
		id
	}

	/// The names of `sessions` that a datagram from `src` reached, in their order.
	fn received(sessions: &mut [&mut Self], mux: &Mux, src: SocketAddr, data: &[u8]) -> Vec<&'static str> {
		dispatch(&mux.registry, src, None, data);
		let mut names = Vec::new();
		for session in sessions {
			while let Ok(packet) = session.inbound.packets.try_recv() {
				assert_eq!(packet.data, data);
				names.push(session.name);
			}
		}
		names
	}
}

async fn mux() -> Mux {
	Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap()
}

/// A peer that re-offers from the address its old session still holds proves it to its new one,
/// which takes the address once its ICE connects. Requests that another session signs meanwhile
/// change nothing. The same for a peer that answers as FFmpeg does.
#[tokio::test]
async fn a_reconnect_takes_the_address_it_proves() {
	for reply in [binding_reply, ffmpeg_reply] {
		let mux = mux().await;
		let src = addr(1);
		let mut old = Session::new(&mux, "old");
		let mut new = Session::new(&mux, "new");
		let mut stranger = Session::new(&mux, "stranger");
		let all = &mut [&mut old, &mut new, &mut stranger];

		// The old session's peer is at the address.
		let request = binding_request(&all[0].creds);
		assert_eq!(Session::received(all, &mux, src, &request), ["old"]);
		let answer = reply(all[0].check(src), &all[0].password);
		assert_eq!(Session::received(all, &mux, src, &answer), ["old"]);
		all[0].route().connect();

		let signed = binding_request(&all[2].creds);
		let ask = |all: &mut [&mut Session]| {
			assert_eq!(Session::received(all, &mux, src, &signed), ["stranger"]);
		};

		ask(all);
		let request = binding_request(&all[1].creds);
		assert_eq!(Session::received(all, &mux, src, &request), ["new"]);
		ask(all);
		assert_eq!(
			Session::received(all, &mux, src, DTLS),
			["old"],
			"a request moved the address"
		);

		// The stranger's own check goes there too, and the peer does not answer it.
		all[2].check(src);
		let id = all[1].check(src);
		ask(all);
		let answer = reply(id, &all[1].password);
		assert_eq!(Session::received(all, &mux, src, &answer), ["new"]);
		ask(all);
		assert_eq!(Session::received(all, &mux, src, DTLS), ["old", "new"]);
		assert_eq!(
			Session::received(all, &mux, src, RTP),
			["old"],
			"the address moved before ICE connected"
		);

		all[2].route().connect();
		all[1].route().connect();
		ask(all);
		assert_eq!(Session::received(all, &mux, src, DTLS), ["new"]);
		assert_eq!(Session::received(all, &mux, src, RTP), ["new"]);
	}
}

/// When a holder ends, its address goes to the session that proved it, or to nobody, however
/// often another one signed requests from it.
#[tokio::test]
async fn an_ended_holder_leaves_its_address_to_a_proved_session() {
	for reconnects in [false, true] {
		let mux = mux().await;
		let src = addr(1);
		let mut old = Session::new(&mux, "old");
		let mut new = Session::new(&mux, "new");
		let mut stranger = Session::new(&mux, "stranger");
		let request = binding_request(&old.creds);
		Session::received(&mut [&mut old], &mux, src, &request);
		let answer = binding_reply(old.check(src), &old.password);
		Session::received(&mut [&mut old], &mux, src, &answer);

		let signed = binding_request(&stranger.creds);
		Session::received(&mut [&mut stranger], &mux, src, &signed);
		if reconnects {
			let answer = binding_reply(new.check(src), &new.password);
			Session::received(&mut [&mut new], &mux, src, &answer);
			Session::received(&mut [&mut stranger], &mux, src, &signed);
		}

		let expected: &[&str] = if reconnects { &["new"] } else { &[] };
		// The session ends before its registration drops.
		let Session {
			inbound, registration, ..
		} = old;
		drop(inbound);
		assert_eq!(
			Session::received(&mut [&mut new, &mut stranger], &mux, src, DTLS),
			expected
		);
		drop(registration);
		assert_eq!(
			Session::received(&mut [&mut new, &mut stranger], &mux, src, RTP),
			expected
		);
	}
}

/// A signed request takes an address nobody holds, until another session's peer proves it. That
/// takes the address at once, before ICE connects.
#[tokio::test]
async fn a_proof_takes_an_address_held_on_a_request() {
	let mux = mux().await;
	let src = addr(1);
	let mut stranger = Session::new(&mux, "stranger");
	let mut peer = Session::new(&mux, "peer");
	let signed = binding_request(&stranger.creds);
	let all = &mut [&mut stranger, &mut peer];
	assert_eq!(Session::received(all, &mux, src, &signed), ["stranger"]);
	assert_eq!(Session::received(all, &mux, src, DTLS), ["stranger"]);

	let request = binding_request(&all[1].creds);
	assert_eq!(Session::received(all, &mux, src, &request), ["peer"]);
	let answer = binding_reply(all[1].check(src), &all[1].password);
	assert_eq!(Session::received(all, &mux, src, &answer), ["peer"]);
	Session::received(all, &mux, src, &signed);
	assert_eq!(Session::received(all, &mux, src, DTLS), ["peer"]);
	assert_eq!(Session::received(all, &mux, src, RTP), ["peer"]);
	assert!(
		mux.registry.lock().unwrap().by_ufrag[&stranger.creds.ufrag]
			.addrs
			.is_empty()
	);
}

/// FFmpeg answers every check it hears, without looking at whom it is for. So an answer proves
/// something only if the session's own peer signed it.
#[tokio::test]
async fn an_answer_the_sessions_peer_did_not_sign_proves_nothing() {
	for reply in [binding_reply, ffmpeg_reply] {
		for held in [false, true] {
			let mux = mux().await;
			let src = addr(1);
			let mut stranger = Session::new(&mux, "stranger");
			let mut peer = Session::new(&mux, "peer");
			if held {
				let request = binding_request(&peer.creds);
				Session::received(&mut [&mut peer], &mux, src, &request);
			}
			stranger.route().connect();
			let answer = reply(stranger.check(src), &peer.password);
			let all = &mut [&mut stranger, &mut peer];
			assert_eq!(Session::received(all, &mux, src, &answer), ["stranger"]);
			let expected: &[&str] = if held { &["peer"] } else { &[] };
			assert_eq!(Session::received(all, &mux, src, DTLS), expected);
			assert_eq!(Session::received(all, &mux, src, RTP), expected);
		}
	}
}

/// A check waits for its peer's own answer, which counts once, only from where the check went, and
/// proves something only if it succeeded.
#[tokio::test]
async fn an_answer_reaches_the_session_that_sent_the_check() {
	let mux = mux().await;
	let (src, elsewhere) = (addr(1), addr(2));
	let mut holder = Session::new(&mux, "holder");
	let mut other = Session::new(&mux, "other");
	let request = binding_request(&holder.creds);
	Session::received(&mut [&mut holder], &mux, src, &request);
	let all = &mut [&mut holder, &mut other];

	let id = all[1].check(src);
	for reply in [binding_reply, ffmpeg_reply] {
		assert_eq!(
			Session::received(all, &mux, src, &reply(id, "another password")),
			["other"]
		);
		assert_eq!(Session::received(all, &mux, src, RTP), ["holder"]);
	}
	let answer = binding_reply(id, &all[1].password);
	assert_eq!(Session::received(all, &mux, elsewhere, &answer), [""; 0]);
	assert_eq!(Session::received(all, &mux, src, &answer), ["other"]);
	assert_eq!(Session::received(all, &mux, src, &answer), [""; 0]);
	assert_eq!(Session::received(all, &mux, src, RTP), ["other"]);

	let mut failed = vec![0; 256];
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let len = StunMessage::binding_role_conflict_reply(all[0].check(src))
		.to_bytes(Some(all[0].password.as_bytes()), &mut failed, |key, parts| {
			hmac.sha1_hmac(key, parts)
		})
		.unwrap();
	all[0].route().connect();
	assert_eq!(Session::received(all, &mux, src, &failed[..len]), ["holder"]);
	assert_eq!(Session::received(all, &mux, src, RTP), ["other"]);
}

/// A connected session takes another address as soon as it answers a check, whether a
/// request or an older session of the same peer holds it. The older one's later checks do not take
/// it back, until the newer one ends.
#[tokio::test]
async fn a_connected_session_follows_its_peer() {
	for proved in [false, true] {
		let mux = mux().await;
		let (first, second) = (addr(1), addr(2));
		let mut older = Session::new(&mux, "older");
		let mut session = Session::new(&mux, "session");
		let all = &mut [&mut older, &mut session];
		let request = binding_request(&all[0].creds);
		Session::received(all, &mux, second, &request);
		all[0].route().connect();
		if proved {
			let answer = binding_reply(all[0].check(second), &all[0].password);
			Session::received(all, &mux, second, &answer);
		}
		let answer = binding_reply(all[1].check(first), &all[1].password);
		Session::received(all, &mux, first, &answer);
		all[1].route().connect();
		assert_eq!(Session::received(all, &mux, second, RTP), ["older"]);

		let answer = binding_reply(all[1].check(second), &all[1].password);
		Session::received(all, &mux, second, &answer);
		assert_eq!(Session::received(all, &mux, second, RTP), ["session"]);
		assert_eq!(Session::received(all, &mux, first, RTP), ["session"]);

		let answer = binding_reply(all[0].check(second), &all[0].password);
		assert_eq!(Session::received(all, &mux, second, &answer), ["older"]);
		assert_eq!(Session::received(all, &mux, second, RTP), ["session"]);
		drop(session);
		let answer = binding_reply(older.check(second), &older.password);
		Session::received(&mut [&mut older], &mux, second, &answer);
		assert_eq!(Session::received(&mut [&mut older], &mux, second, RTP), ["older"]);
	}
}

/// Two live sessions prove one address. It stays with the newer one while that one's peer answers,
/// and [`CONSENT`] longer. Then the older one's next proof takes it, at once if its ICE connected.
/// Otherwise it waits, but no longer than the newer one's peer is silent.
#[tokio::test(start_paused = true)]
async fn a_stale_proof_yields_to_an_older_session() {
	for connected in [true, false] {
		let mux = mux().await;
		let src = addr(1);
		let mut older = Session::new(&mux, "older");
		let mut newer = Session::new(&mux, "newer");
		let mut stranger = Session::new(&mux, "stranger");
		let signed = binding_request(&stranger.creds);
		let all = &mut [&mut older, &mut newer, &mut stranger];
		let prove = |all: &mut [&mut Session], i: usize| {
			let answer = binding_reply(all[i].check(src), &all[i].password);
			assert_eq!(Session::received(all, &mux, src, &answer), [all[i].name]);
		};
		if connected {
			all[0].route().connect();
		}
		all[1].route().connect();
		for _ in 0..30 {
			prove(all, 1);
			kio::clock::sleep(Duration::from_secs(3)).await;
			prove(all, 0);
			assert_eq!(Session::received(all, &mux, src, DTLS), ["newer"]);
		}

		kio::clock::sleep(CONSENT - Duration::from_secs(4)).await;
		prove(all, 0);
		assert_eq!(Session::received(all, &mux, src, DTLS), ["newer"]);
		kio::clock::sleep(Duration::from_secs(1)).await;
		// Only another proof moves it.
		assert_eq!(Session::received(all, &mux, src, &signed), ["stranger"]);
		assert_eq!(Session::received(all, &mux, src, DTLS), ["newer"]);
		prove(all, 0);
		if !connected {
			assert_eq!(Session::received(all, &mux, src, DTLS), ["older", "newer"]);
			assert_eq!(Session::received(all, &mux, src, RTP), ["newer"]);
			prove(all, 1);
			assert_eq!(Session::received(all, &mux, src, DTLS), ["newer"]);
			kio::clock::sleep(CONSENT).await;
			prove(all, 0);
			all[0].route().connect();
		}
		assert_eq!(Session::received(all, &mux, src, DTLS), ["older"]);
		assert_eq!(Session::received(all, &mux, src, RTP), ["older"]);
		// The newer one is still the newer one.
		prove(all, 1);
		assert_eq!(Session::received(all, &mux, src, RTP), ["newer"]);
	}
}

/// Requests take only the place of addresses the session did not prove, however long ago it proved
/// the others.
#[tokio::test]
async fn a_request_costs_no_proved_address() {
	let mux = mux().await;
	let mut session = Session::new(&mux, "session");
	let request = binding_request(&session.creds);
	let holds = |port: u16| {
		let registry = mux.registry.lock().unwrap();
		registry.by_addr.contains_key(&addr(port))
	};
	let proved = 1..=MAX_ADDRS as u16;
	for port in proved.clone() {
		for other in 0..2 * MAX_ADDRS as u16 {
			Session::received(&mut [&mut session], &mux, addr(1_000 + other), &request);
		}
		let answer = binding_reply(session.check(addr(port)), &session.password);
		Session::received(&mut [&mut session], &mux, addr(port), &answer);
		assert!((1..=port).all(holds), "a request took the place of a proved address");
		assert_eq!(mux.registry.lock().unwrap().by_addr.len(), MAX_ADDRS);
	}
	// Only another proof takes the place of the oldest.
	Session::received(&mut [&mut session], &mux, addr(1_000), &request);
	assert!(proved.clone().all(holds) && !holds(1_000));
	let answer = binding_reply(session.check(addr(1_000)), &session.password);
	Session::received(&mut [&mut session], &mux, addr(1_000), &answer);
	assert!(!holds(1) && (2..=MAX_ADDRS as u16).all(holds) && holds(1_000));
}

/// A session keeps its last [`CHECKS`] unanswered checks and [`MAX_ADDRS`] addresses, however
/// many it sends and signs, and its end leaves nothing.
#[tokio::test]
async fn a_session_keeps_its_latest_checks_and_addresses() {
	let mux = mux().await;
	let mut stranger = Session::new(&mux, "stranger");
	let request = binding_request(&stranger.creds);
	let sent: Vec<_> = (1..=1_000)
		.map(|port| {
			Session::received(&mut [&mut stranger], &mux, addr(port), &request);
			(port, stranger.check(addr(port)))
		})
		.collect();
	{
		let registry = mux.registry.lock().unwrap();
		assert_eq!(registry.by_addr.len(), MAX_ADDRS);
		assert_eq!(registry.checks.len(), CHECKS);
		assert_eq!(registry.by_ufrag[&stranger.creds.ufrag].checks.len(), CHECKS);
	}
	let answered = (sent.iter())
		.filter(|(port, id)| {
			let answer = binding_reply(*id, &stranger.password);
			!Session::received(&mut [&mut stranger], &mux, addr(*port), &answer).is_empty()
		})
		.map(|(port, _)| *port);
	assert!(
		answered.eq(1_001 - CHECKS as u16..=1_000),
		"the latest checks were not kept"
	);
	assert_eq!(mux.registry.lock().unwrap().by_addr.len(), MAX_ADDRS);

	stranger.check(addr(1));
	let Session {
		inbound, registration, ..
	} = stranger;
	drop(registration);
	// The agent can outlive its registration, such as to send its close.
	inbound.route.as_ref().unwrap().check(TransId::new(), addr(1));
	inbound.route.as_ref().unwrap().connect();
	let registry = mux.registry.lock().unwrap();
	assert!(registry.by_ufrag.is_empty() && registry.by_addr.is_empty() && registry.checks.is_empty());
}
