//! The shared media socket's demux, driven by datagrams from anyone: the body of the `stun` fuzz
//! target (see [`crate::fuzz`]).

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
	/// The session's ICE connected after `src` answered one of its checks.
	Confirm(usize, SocketAddr),
}

/// Read the next step: a tag byte whose remainder modulo 6 is the kind (raw or re-signed datagram,
/// close, deregister, confirm) and whose quotient picks the session, then a source byte, then for a
/// datagram a length byte and that many bytes.
fn step<'a>(data: &mut &'a [u8]) -> Option<Step<'a>> {
	let (&[tag, src], rest) = data.split_first_chunk::<2>()?;
	*data = rest;
	let session = usize::from(tag / 6) % SESSIONS;
	let src = source(src);
	Some(match tag % 6 {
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
		_ => Step::Confirm(session, src),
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

/// Datagrams to the shared socket from sources anyone can claim, interleaved with sessions ending
/// and connecting.
///
/// Every session holds or claims at most [`MAX_ADDRS`] addresses, each named in its list exactly when
/// it holds or claims it, and an ended registration leaves nothing behind. A datagram nobody signed
/// moves no address to a session that neither held nor claimed it, and a request a session's peer
/// signed reaches that session.
pub(crate) fn stun(mut data: &[u8]) -> bool {
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let registry = Arc::new(Mutex::new(Registry {
		hmac,
		by_ufrag: HashMap::new(),
		by_addr: HashMap::new(),
		claims: HashMap::new(),
	}));
	let mut sessions: Vec<_> = (0..SESSIONS)
		.map(|index| {
			let creds = IceCreds {
				ufrag: format!("ufrag{index}"),
				pass: format!("password{index}"),
			};
			let (sender, inbox) = mpsc::channel(1);
			registry.lock().unwrap().register(&creds, sender);
			let registration = Registration {
				ufrag: creds.ufrag.clone(),
				registry: registry.clone(),
			};
			(creds, Some(inbox), Some(registration))
		})
		.collect();

	let mut accepted = false;
	while let Some(step) = step(&mut data) {
		match step {
			Step::Datagram { src, sign, data } => {
				let signer = sign.map(|index| &sessions[index]);
				let resigned = signer.and_then(|(creds, ..)| signed(data, &creds.pass, hmac));
				let datagram = resigned.as_deref().unwrap_or(data);
				// Raw inputs can already carry a valid signature for our fixed credentials.
				let expected = StunMessage::parse(datagram)
					.ok()
					.filter(|m| m.is_binding_request())
					.and_then(|request| {
						let (local, _) = request.split_username()?;
						let (creds, ..) = sessions
							.iter()
							.find(|(creds, _, registration)| registration.is_some() && creds.ufrag == local)?;
						let valid = if resigned.is_some() {
							signer.is_some_and(|(signed, ..)| signed.ufrag == local)
						} else {
							request.verify(creds.pass.as_bytes(), |key, payloads| hmac.sha1_hmac(key, payloads))
						};
						valid.then_some(&creds.ufrag)
					});
				let mut registry = registry.lock().unwrap();
				let (held, claimed) = (registry.by_addr.clone(), registry.claims.clone());
				let ([first, _], verified) = registry.route(src, &Datagram::parse(datagram));
				if verified {
					accepted = true;
					let named = first.expect("a verified request reaches a session");
					assert!(
						expected == Some(&named.ufrag),
						"a request verified for a session whose peer did not sign it"
					);
				} else {
					assert!(expected.is_none(), "a request its session's peer signed was refused");
					unmoved(&registry, &held, &claimed);
				}
			}
			Step::Close(index) => sessions[index].1 = None,
			Step::Deregister(index) => sessions[index].2 = None,
			Step::Confirm(index, src) => {
				if sessions[index].2.is_some() {
					let route = Route {
						state: unused_state(),
						paths: VecDeque::new(),
						ufrag: sessions[index].0.ufrag.clone(),
						registry: registry.clone(),
					};
					route.confirm(src);
				}
			}
		}
		consistent(&registry.lock().unwrap());
	}
	accepted
}

/// Assert that every address held or claimed now belongs to a session that held or claimed it
/// before, unless the one before ended.
fn unmoved(registry: &Registry, held: &HashMap<SocketAddr, Arc<Entry>>, claimed: &HashMap<SocketAddr, Arc<Entry>>) {
	let had = |addr: &SocketAddr, entry: &Arc<Entry>| {
		[held.get(addr), claimed.get(addr)]
			.into_iter()
			.flatten()
			.any(|before| Arc::ptr_eq(before, entry))
	};
	for (addr, entry) in registry.by_addr.iter().chain(&registry.claims) {
		assert!(
			had(addr, entry),
			"an unsigned datagram moved {addr} to session {}",
			entry.ufrag
		);
	}
}

/// Assert the registry's indexes agree.
fn consistent(registry: &Registry) {
	for (ufrag, session) in &registry.by_ufrag {
		assert!(
			session.addrs.len() <= MAX_ADDRS,
			"{ufrag} holds {} addresses",
			session.addrs.len()
		);
		for (index, addr) in session.addrs.iter().enumerate() {
			assert!(
				!session.addrs.range(..index).any(|other| other == addr),
				"{ufrag} lists {addr} twice"
			);
			// An ended session's address goes to its claimant, or nobody, before its registration
			// drops and takes its list with it.
			if session.entry.sender.is_closed() {
				continue;
			}
			let held = [registry.by_addr.get(addr), registry.claims.get(addr)]
				.into_iter()
				.flatten()
				.any(|entry| Arc::ptr_eq(entry, &session.entry));
			assert!(held, "{ufrag} lists {addr} without holding or claiming it");
		}
	}
	for (addr, entry) in registry.by_addr.iter().chain(&registry.claims) {
		let session = registry
			.by_ufrag
			.get(&entry.ufrag)
			.unwrap_or_else(|| panic!("{addr} belongs to the ended {}", entry.ufrag));
		assert!(
			session.addrs.contains(addr),
			"{} holds or claims {addr} without listing it",
			entry.ufrag
		);
	}
}

/// A socket state for a [`Route`] that never sends.
fn unused_state() -> Arc<UdpSocketState> {
	static STATE: std::sync::LazyLock<Arc<UdpSocketState>> = std::sync::LazyLock::new(|| {
		let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("a loopback socket binds");
		Arc::new(UdpSocketState::new((&socket).into()).expect("a socket has state"))
	});
	STATE.clone()
}

/// Binding requests to each session, signed and not, from contending sources, with sessions ending
/// and connecting between them.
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
		let mut step = vec![kind + 6 * session as u8, src, data.len() as u8];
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
		// A second session claims it, connects, and takes it.
		[
			datagram(1, 0, 0, &request(0)),
			datagram(1, 1, 0, &request(1)),
			datagram(0, 0, 0, &reply),
			vec![4 + 6, 0],
			datagram(0, 0, 0, &dtls),
		]
		.concat(),
		// A forged request, then the holder ends and its claimant inherits the address.
		[
			datagram(1, 0, 1, &request(0)),
			datagram(0, 2, 1, &request(2)),
			datagram(1, 2, 1, &request(2)),
			vec![2, 1],
			datagram(0, 0, 1, &dtls),
			vec![3, 1],
		]
		.concat(),
		// Every source signed by one session, past its share, so it drops its oldest.
		(0..SOURCES).flat_map(|src| datagram(1, 1, src, &request(1))).collect(),
	]
}
