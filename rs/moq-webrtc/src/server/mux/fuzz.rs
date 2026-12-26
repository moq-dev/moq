//! The shared media socket's demux, driven by datagrams from anyone: the body of the `stun` fuzz
//! target (see [`crate::fuzz`]).

use std::collections::HashSet;
use std::net::Ipv6Addr;

use super::*;

/// The sessions registered on the fuzzed mux, each with a password only its peer knows.
const SESSIONS: usize = 3;

/// How many sources a datagram can claim: enough that one session's peer signs past its share of
/// [`MAX_ADDRS`], few enough that sessions contend for them.
const SOURCES: u8 = MAX_ADDRS as u8 + 2;

/// The source a datagram claims, the last two over IPv6.
fn source(index: u8) -> SocketAddr {
	let n = index % SOURCES;
	if n < SOURCES - 2 {
		SocketAddr::from(([192, 0, 2, 1], 5000 + u16::from(n)))
	} else {
		SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 5000 + u16::from(n)))
	}
}

/// One step of the input.
enum Step<'a> {
	/// A datagram from `src`, signed with session `sign`'s password if it is a binding request.
	Datagram {
		src: SocketAddr,
		sign: Option<usize>,
		data: &'a [u8],
	},
	/// The session's inbox closes: it ended, and its registration has yet to drop.
	Close(usize),
	/// The session's registration drops.
	Deregister(usize),
	/// The session's ICE connected.
	Connect(usize),
	/// The session sends a check to an address.
	Check(usize, SocketAddr),
	/// Half of [`CONSENT`] passes.
	Wait,
	/// A successful answer from `src` to the session's latest check, signed by session `signer`'s
	/// peer. It leaves out XOR-MAPPED-ADDRESS, as FFmpeg does, unless `mapped`.
	Answer {
		session: usize,
		signer: usize,
		src: SocketAddr,
		mapped: bool,
	},
}

/// How many kinds of step there are.
const KINDS: u8 = 9;

/// Read the next step: a tag byte whose remainder modulo [`KINDS`] is the kind (raw or re-signed
/// datagram, close, deregister, connect, check, answer, answer from another session's peer, wait)
/// and whose quotient picks the session and an answer's form, then a source byte, then for a
/// datagram a length byte and that many bytes.
fn step<'a>(data: &mut &'a [u8]) -> Option<Step<'a>> {
	let (&[tag, src], rest) = data.split_first_chunk::<2>()?;
	*data = rest;
	let choice = usize::from(tag / KINDS);
	let (session, mapped) = (choice % SESSIONS, (choice / SESSIONS).is_multiple_of(2));
	let src = source(src);
	Some(match tag % KINDS {
		kind @ (0 | 1) => {
			let (&len, rest) = data.split_first()?;
			let (datagram, rest) = rest.split_at(usize::from(len).min(rest.len()));
			*data = rest;
			Step::Datagram {
				src,
				sign: (kind == 1).then_some(session),
				data: datagram,
			}
		}
		2 => Step::Close(session),
		3 => Step::Deregister(session),
		4 => Step::Connect(session),
		5 => Step::Check(session, src),
		8 => Step::Wait,
		kind => Step::Answer {
			session,
			signer: if kind == 6 { session } else { (session + 1) % SESSIONS },
			src,
			mapped,
		},
	})
}

/// A binding request signed with `pass`, as only that session's peer can, or the datagram as it
/// came when it is not one.
fn signed(data: &[u8], pass: &str, hmac: &dyn str0m::crypto::Sha1HmacProvider) -> Option<Vec<u8>> {
	let message = StunMessage::parse(data).ok()?;
	if !message.is_binding_request() {
		return None;
	}
	let mut buf = vec![0; data.len() + 64];
	let len = message
		.to_bytes(Some(pass.as_bytes()), &mut buf, |key, payloads| {
			hmac.sha1_hmac(key, payloads)
		})
		.ok()?;
	buf.truncate(len);
	Some(buf)
}

/// A successful answer to check `id` signed with `password`.
fn answer(id: TransId, password: &str, mapped: bool, hmac: &dyn str0m::crypto::Sha1HmacProvider) -> Vec<u8> {
	if !mapped {
		return crate::ice::ffmpeg_reply(id, password);
	}
	let mut buf = vec![0; 256];
	let len = StunMessage::binding_reply(id, source(0))
		.to_bytes(Some(password.as_bytes()), &mut buf, |key, payloads| {
			hmac.sha1_hmac(key, payloads)
		})
		.expect("a reply serializes");
	buf.truncate(len);
	buf
}

fn ufrag(session: usize) -> String {
	format!("ufrag{session}")
}

/// A session on the fuzzed mux, and what its peer did, never read back from the table.
struct Peer {
	creds: IceCreds,
	password: String,
	inbox: Option<mpsc::Receiver<Packet>>,
	registration: Option<Registration>,
	connected: bool,
	/// Its last [`CHECKS`] that its peer has yet to answer.
	sent: VecDeque<Check>,
	/// The addresses that answered one with its peer's signature.
	proved: HashSet<SocketAddr>,
	/// The addresses its peer signed a request from.
	signed: HashSet<SocketAddr>,
}

/// Datagrams to the shared socket from contending sources, interleaved with sessions sending
/// checks, connecting and ending.
///
/// Every session keeps at most [`MAX_ADDRS`] addresses and [`CHECKS`] checks, each named in its list
/// exactly when the table names the session for it, and an ended registration leaves nothing
/// behind. A request a session's peer signed reaches that session, and an answer reaches only the
/// session whose check it answers, until that session's peer signed one. A session holds only an
/// address its peer signed a request from while nobody else did, or one that answered its check
/// with its peer's signature. Only a connected session takes one from another that proved it, which
/// is older or did so [`CONSENT`] ago. No request costs a session an address that it proved.
pub(crate) fn stun(mut data: &[u8]) -> bool {
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let registry = Arc::new(Mutex::new(Registry::new()));
	let mut peers: Vec<_> = (0..SESSIONS)
		.map(|index| {
			let creds = IceCreds {
				ufrag: ufrag(index),
				pass: format!("password{index}"),
			};
			let password = format!("peer{index}");
			let (sender, inbox) = mpsc::channel(1);
			registry
				.lock()
				.unwrap()
				.register(&creds, Some(password.clone()), None, sender);
			let registration = Registration {
				ufrag: creds.ufrag.clone(),
				registry: registry.clone(),
			};
			Peer {
				creds,
				password,
				inbox: Some(inbox),
				registration: Some(registration),
				connected: false,
				sent: VecDeque::new(),
				proved: HashSet::new(),
				signed: HashSet::new(),
			}
		})
		.collect();

	let mut accepted = false;
	let mut now = Instant::now();
	while let Some(step) = step(&mut data) {
		let before = registry.lock().unwrap().by_addr.clone();
		// The session whose peer signed something, and so may give up an address of its own.
		let mut acted = None;
		match step {
			Step::Datagram { src, sign, data } => {
				let resigned = sign.and_then(|index| signed(data, &peers[index].creds.pass, hmac));
				let datagram = resigned.as_deref().unwrap_or(data);
				// Raw inputs can already carry a valid signature for our fixed credentials.
				let expected = StunMessage::parse(datagram)
					.ok()
					.filter(|m| m.is_binding_request())
					.and_then(|request| {
						let (local, _) = request.split_username()?;
						let index =
							(peers.iter()).position(|peer| peer.registration.is_some() && peer.creds.ufrag == local)?;
						let valid = if resigned.is_some() {
							sign == Some(index)
						} else {
							request.verify(peers[index].creds.pass.as_bytes(), |key, payloads| {
								hmac.sha1_hmac(key, payloads)
							})
						};
						valid.then_some(index)
					});
				let parsed = Datagram::parse(datagram);
				let ([first, next], verified) = registry.lock().unwrap().route(src, &parsed, now);
				if verified {
					accepted = true;
					let named = first.expect("a verified request reaches a session");
					assert!(
						expected.is_some_and(|index| peers[index].creds.ufrag == named.ufrag),
						"a request verified for a session whose peer did not sign it"
					);
					peers[expected.expect("just matched")].signed.insert(src);
					acted = expected.map(|index| (index, Signed::Request));
				} else {
					assert!(expected.is_none(), "a request its session's peer signed was refused");
					assert!(
						!matches!(parsed, Datagram::Answer(_)) || first.is_none(),
						"an answer to no check reached a session"
					);
					assert!(
						next.is_none() || matches!(parsed, Datagram::Dtls),
						"only DTLS reaches two sessions"
					);
				}
			}
			Step::Close(index) => {
				peers[index].inbox = None;
				peers[index].connected = false;
			}
			Step::Deregister(index) => peers[index].registration = None,
			Step::Connect(index) => {
				if peers[index].inbox.is_some() {
					registry.lock().unwrap().connect(&ufrag(index));
					peers[index].connected = true;
				}
			}
			Step::Check(index, dst) => {
				let check = (TransId::new(), dst);
				registry.lock().unwrap().check(&ufrag(index), check);
				peers[index].sent.push_back(check);
				if peers[index].sent.len() > CHECKS {
					peers[index].sent.pop_front();
				}
			}
			Step::Wait => now = now.saturating_add(CONSENT / 2),
			Step::Answer {
				session,
				signer,
				src,
				mapped,
			} => {
				let Some(&(id, dst)) = peers[session].sent.back() else {
					continue;
				};
				let data = answer(id, &peers[signer].password, mapped, hmac);
				let (targets, proved) = registry.lock().unwrap().route(src, &Datagram::parse(&data), now);
				let answers = src == dst && peers[session].registration.is_some();
				let reached: Vec<_> = targets.iter().flatten().map(|entry| entry.ufrag.clone()).collect();
				assert_eq!(
					reached,
					Vec::from_iter(answers.then(|| ufrag(session))),
					"an answer strayed"
				);
				assert_eq!(
					proved,
					answers && signer == session,
					"an answer's signature was misread"
				);
				if proved {
					accepted = true;
					peers[session].sent.pop_back();
					peers[session].proved.insert(src);
					acted = Some((session, Signed::Answer));
				}
			}
		}
		let registry = registry.lock().unwrap();
		consistent(&registry);
		earned(&registry, &before, &peers, acted, now);
	}
	accepted
}

/// What a session's peer signed.
#[derive(Clone, Copy, PartialEq)]
enum Signed {
	Request,
	Answer,
}

/// Assert that every session earned the addresses it holds, given whose they were `before`.
fn earned(
	registry: &Registry,
	before: &HashMap<SocketAddr, Hold>,
	peers: &[Peer],
	acted: Option<(usize, Signed)>,
	now: Instant,
) {
	let peer = |entry: &Arc<Entry>| {
		(peers.iter())
			.position(|peer| peer.creds.ufrag == entry.ufrag)
			.expect("a fuzzed session")
	};
	for session in registry.by_ufrag.values() {
		let model = &peers[peer(&session.entry)];
		assert!(
			model.inbox.is_none() || model.connected != registry.pending.contains_key(&session.entry.order),
			"{} is pending once connected, or neither",
			session.entry.ufrag
		);
	}
	for (addr, hold) in &registry.by_addr {
		match hold {
			Hold::Signed(holder) => assert!(peers[peer(holder)].signed.contains(addr), "{addr} was not asked for"),
			Hold::Proved { .. } => assert!(
				hold.entries().all(|entry| peers[peer(entry)].proved.contains(addr)),
				"{addr} never answered its session"
			),
		}
	}
	for (addr, held) in before {
		let holder = held.holder();
		let live = peers[peer(holder)].registration.is_some() && !holder.sender.is_closed();
		let after = registry.by_addr.get(addr);
		if !live || after.is_some_and(|after| Arc::ptr_eq(after.holder(), holder)) {
			continue;
		}
		match (held, after) {
			// Past its share, a session gives up an address of its own.
			(Hold::Signed(_), _) if acted.is_some_and(|(index, _)| index == peer(holder)) => {}
			(Hold::Proved { .. }, _) if acted == Some((peer(holder), Signed::Answer)) => {}
			(Hold::Signed(_), Some(Hold::Proved { .. })) => {}
			(Hold::Proved { holder, .. }, Some(Hold::Proved { holder: taker, .. })) => assert!(
				peers[peer(&taker.entry)].connected
					&& (taker.entry.order > holder.entry.order || now.duration_since(holder.at) >= CONSENT),
				"{addr} moved from the session that proved it"
			),
			_ => panic!("{addr} left its live session"),
		}
	}
}

/// Assert the registry's indexes agree.
fn consistent(registry: &Registry) {
	for (order, pending) in &registry.pending {
		let session = registry.by_ufrag.get(&pending.ufrag);
		assert_eq!(
			session.map(|session| session.entry.order),
			Some(*order),
			"{} is pending but not registered",
			pending.ufrag
		);
	}
	for (ufrag, session) in &registry.by_ufrag {
		assert!(
			session.addrs.len() <= MAX_ADDRS && session.checks.len() <= CHECKS,
			"{ufrag} keeps {} addresses and {} checks",
			session.addrs.len(),
			session.checks.len()
		);
		for (index, addr) in session.addrs.iter().enumerate() {
			assert!(
				!session.addrs.range(..index).any(|other| other == addr),
				"{ufrag} lists {addr} twice"
			);
			assert!(
				(registry.by_addr.get(addr)).is_some_and(|hold| hold.names(&session.entry)),
				"{ufrag} lists {addr}, which does not name it"
			);
		}
		for check in &session.checks {
			assert!(
				(registry.checks.get(check)).is_some_and(|entry| Arc::ptr_eq(entry, &session.entry)),
				"{ufrag} lists a check that is not its own"
			);
		}
	}
	for (addr, entry) in (registry.by_addr.iter()).flat_map(|(addr, hold)| hold.entries().map(move |e| (addr, e))) {
		let session = registry
			.by_ufrag
			.get(&entry.ufrag)
			.unwrap_or_else(|| panic!("{addr} belongs to the ended {}", entry.ufrag));
		assert!(
			session.addrs.contains(addr),
			"{} has {addr} without listing it",
			entry.ufrag
		);
	}
	let listed: usize = registry.by_ufrag.values().map(|session| session.checks.len()).sum();
	assert_eq!(registry.checks.len(), listed, "a check outlived its session");
}

/// Binding requests to each session, signed and not, and answers to their checks from contending
/// sources, with sessions connecting and ending between them.
pub(crate) fn seeds() -> Vec<Vec<u8>> {
	let request = |session: usize| {
		let username = format!("ufrag{session}:peer");
		let message = StunMessage::binding_request(&username, str0m::ice::TransId::new(), true, 0, 0, false);
		let mut buf = vec![0; 256];
		let len = message
			// A forged signature: str0m parses no unsigned request, and the target re-signs it.
			.to_bytes(Some(b"forged"), &mut buf, |_, _| [0; 20])
			.expect("a request serializes");
		buf.truncate(len);
		buf
	};
	let datagram = |kind: u8, session: usize, src: u8, data: &[u8]| {
		let mut step = vec![kind + KINDS * session as u8, src, data.len() as u8];
		step.extend_from_slice(data);
		step
	};
	let reply = {
		let mut buf = vec![0; 256];
		let len = StunMessage::binding_reply(str0m::ice::TransId::new(), source(0))
			.to_bytes(Some(b"forged"), &mut buf, |_, _| [0; 20])
			.expect("a reply serializes");
		buf.truncate(len);
		buf
	};
	let dtls = [22, 254, 253, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	// Steps without a datagram. An answer is mapped for the first `SESSIONS` choices.
	let event = |kind: u8, session: usize, src: u8| vec![kind + KINDS * session as u8, src];
	const CLOSE: u8 = 2;
	const DEREGISTER: u8 = 3;
	const CONNECT: u8 = 4;
	const CHECK: u8 = 5;
	const ANSWER: u8 = 6;
	const STRANGER: u8 = 7;
	const WAIT: u8 = 8;

	vec![
		// A raw request can already carry a valid signature.
		datagram(
			0,
			0,
			0,
			&signed(
				&request(0),
				"password0",
				rind_str0m::default_provider().sha1_hmac_provider,
			)
			.unwrap(),
		),
		// A session takes an address, and its peer's DTLS follows.
		[datagram(1, 0, 0, &request(0)), datagram(0, 0, 0, &dtls)].concat(),
		// A second session proves it, connects, and takes it. The first one's next check, and
		// one another peer answers, do not take it back.
		[
			datagram(1, 0, 0, &request(0)),
			event(CHECK, 0, 0),
			event(ANSWER, 0, 0),
			event(CONNECT, 0, 0),
			datagram(1, 1, 0, &request(1)),
			event(CHECK, 1, 0),
			event(ANSWER, 1, 0),
			datagram(0, 0, 0, &dtls),
			event(CONNECT, 1, 0),
			datagram(0, 0, 0, &dtls),
			event(CHECK, 0, 0),
			event(ANSWER, SESSIONS, 0),
			event(CHECK, 2, 0),
			event(STRANGER, 2, 0),
			event(STRANGER, SESSIONS + 2, 0),
			datagram(0, 0, 0, &reply),
			datagram(0, 0, 0, &dtls),
		]
		.concat(),
		// The first one gets it once the second one stopped answering, and the peer's own answer
		// counts after another's to the same check.
		[
			event(CONNECT, 0, 0),
			event(CONNECT, 1, 0),
			event(CHECK, 1, 0),
			event(ANSWER, 1, 0),
			event(WAIT, 0, 0),
			event(CHECK, 0, 0),
			event(ANSWER, 0, 0),
			datagram(0, 0, 0, &dtls),
			event(WAIT, 0, 0),
			event(CHECK, 0, 0),
			event(STRANGER, 0, 0),
			event(ANSWER, 0, 0),
			datagram(0, 0, 0, &dtls),
		]
		.concat(),
		// A second session signs a request, then the holder ends, and its address goes to the one
		// session it answered.
		[
			datagram(1, 0, 1, &request(0)),
			event(CHECK, 0, 1),
			event(ANSWER, SESSIONS, 1),
			datagram(0, 2, 1, &request(2)),
			datagram(1, 2, 1, &request(2)),
			event(CHECK, 1, 1),
			event(ANSWER, 1, 1),
			event(CLOSE, 0, 1),
			datagram(0, 0, 1, &dtls),
			event(DEREGISTER, 0, 1),
			event(DEREGISTER, 1, 1),
			datagram(1, 2, 1, &request(2)),
			datagram(0, 0, 1, &dtls),
		]
		.concat(),
		// Every source signed by one session, past its share, so it drops its oldest, but not the one
		// that it proved.
		[event(CHECK, 1, 0), event(ANSWER, 1, 0)]
			.into_iter()
			.chain((0..SOURCES).map(|src| datagram(1, 1, src, &request(1))))
			.flatten()
			.collect(),
		// The same for its checks, whose oldest go unanswered.
		(0..CHECKS as u8 + 2)
			.flat_map(|src| event(CHECK, 1, src))
			.chain(event(ANSWER, 1, CHECKS as u8 + 1))
			.collect(),
	]
}
