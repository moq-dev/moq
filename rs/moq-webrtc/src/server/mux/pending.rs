//! How many sessions the table keeps, and which one gives way.

use super::*;

/// A registered session, whose inbox tells whether it was evicted.
struct Session {
	creds: IceCreds,
	inbound: Inbound,
	_registration: Registration,
}

impl Session {
	fn new(mux: &Mux, source: Option<&str>) -> Self {
		let source = source.map(|ip| ip.parse().unwrap());
		let (creds, inbound, registration) = mux.register(None, source).unwrap();
		Self {
			creds,
			inbound,
			_registration: registration,
		}
	}

	fn connect(&self) -> bool {
		self.inbound.route.as_ref().unwrap().connect()
	}

	/// Whether the table still routes to it. One it evicted is told why.
	fn live(&mut self) -> bool {
		if !self.inbound.packets.is_closed() {
			return true;
		}
		let failure = self.inbound.failure.as_mut().unwrap().try_recv();
		assert!(matches!(failure, Ok(crate::ice::Error::Full)), "{failure:?}");
		false
	}
}

async fn mux() -> Mux {
	Mux::bind("127.0.0.1:0".parse().unwrap(), &[]).await.unwrap()
}

fn pending(mux: &Mux) -> usize {
	mux.registry.lock().unwrap().pending.len()
}

/// A flood from one source evicts its own oldest offers, never another source's or a connected
/// session, however old.
#[tokio::test]
async fn a_flood_evicts_its_own_oldest() {
	for (flood, other) in [("192.0.2.1", "192.0.2.2"), ("2001:db8::", "2001:db8:0:1::1")] {
		let mux = mux().await;
		let mut connected = Session::new(&mux, Some(flood));
		assert!(connected.connect());
		let mut waiting = Session::new(&mux, Some(other));
		// One IPv6 host picks any address of its /64.
		let source = |i: usize| match flood.contains(':') {
			true => format!("{flood}{i:x}"),
			false => format!("::ffff:{flood}"),
		};
		let mut flooding: Vec<_> = (0..MAX_PENDING + 10)
			.map(|i| Session::new(&mux, Some(&source(i))))
			.collect();
		assert_eq!(pending(&mux), MAX_PENDING);
		assert!(connected.live() && waiting.live());
		let live: Vec<_> = flooding.iter_mut().map(Session::live).collect();
		// The other source's offer takes one of the places.
		let evicted = 11;
		assert!(live[..evicted].iter().all(|live| !live) && live[evicted..].iter().all(|live| *live));

		// A third source gets in at the flood's expense too.
		let mut third = Session::new(&mux, Some("198.51.100.1"));
		assert!(third.live() && waiting.live() && !flooding[evicted].live());
		assert!(waiting.connect() && third.connect());
	}
}

/// Behind a proxy every offer has one source, and with no address known none is told apart. All of
/// the budget is there for them, and the oldest gives way.
#[tokio::test]
async fn one_shared_source_gets_the_whole_budget() {
	for source in [Some("127.0.0.1"), None] {
		let mux = mux().await;
		let mut sessions: Vec<_> = (0..MAX_PENDING).map(|_| Session::new(&mux, source)).collect();
		assert!(sessions.iter_mut().all(Session::live));
		let mut late = Session::new(&mux, source);
		assert!(late.live() && !sessions[0].live() && sessions[1].live());

		// One that connects or ends frees its place.
		assert!(sessions[1].connect());
		drop(sessions.pop());
		assert_eq!(pending(&mux), MAX_PENDING - 2);
		let _more = [Session::new(&mux, source), Session::new(&mux, source)];
		assert!(sessions[1..].iter_mut().all(Session::live));
	}
}

/// An evicted session leaves nothing behind, and its registration no longer matters.
#[tokio::test]
async fn an_evicted_session_leaves_its_address() {
	let mux = mux().await;
	let src = "198.51.100.7:1".parse().unwrap();
	let oldest = Session::new(&mux, None);
	dispatch(&mux.registry, src, None, &tests::binding_request(&oldest.creds));
	oldest.inbound.route.as_ref().unwrap().check(TransId::new(), src);
	let sessions: Vec<_> = (0..MAX_PENDING).map(|_| Session::new(&mux, None)).collect();
	{
		let registry = mux.registry.lock().unwrap();
		assert!(registry.by_addr.is_empty() && registry.checks.is_empty());
		assert_eq!(registry.by_ufrag.len(), MAX_PENDING);
	}
	drop(oldest);
	assert_eq!(pending(&mux), MAX_PENDING);
	drop(sessions);
	assert_eq!(pending(&mux), 0);
}

/// A limit counts connected sessions alone: it refuses offers while they fill it, and a session
/// that offered in time but connects too late.
#[tokio::test]
async fn a_limit_counts_connected_sessions() {
	let mux = mux().await;
	mux.limit(Some(2));
	let sessions: Vec<_> = (0..10).map(|_| Session::new(&mux, None)).collect();
	assert!(sessions[0].connect() && sessions[1].connect());
	assert!(sessions[0].connect(), "reconnecting its ICE counted twice");
	assert!(matches!(mux.register(None, None), Err(Error::SessionLimit)));
	assert!(!sessions[2].connect());
	assert_eq!(pending(&mux), 7);

	drop(sessions);
	assert!(Session::new(&mux, None).connect());
}

/// Direct WHIP and WHEP offers from the same IP share a pending budget. An earlier offer
/// from a different IP survives even when everyone else has only one offer pending.
#[kio::test]
async fn direct_offers_evict_the_busiest_sources_oldest() {
	use crate::peer::{self, Net};
	use crate::server::{whep, whip};
	use str0m::media::Direction;

	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let live = origin.route("live", Default::default()).unwrap();
	let mut catalog = moq_mux::catalog::Producer::new(&mut live.broadcast().clone(), Default::default()).unwrap();
	catalog.modify(None).unwrap().audio.renditions.insert(
		"opus".into(),
		hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
	);

	let offer = peer::absent(Direction::SendOnly).to_sdp_string();
	let publish = |path, remote| {
		let mut request = whip::Request::new(&origin, moq_net::Path::from_static(path), &offer);
		request.remote = Some(remote);
		whip::accept(&net.server, request)
	};
	let _first = publish("first", "192.0.2.1".parse().unwrap()).await.unwrap();
	let busy = "192.0.2.2".parse().unwrap();
	let subscriber = origin.consume();
	let view = peer::absent(Direction::RecvOnly).to_sdp_string();
	let mut request = whep::Request::new(&subscriber, moq_net::Path::from_static("live"), &view);
	request.remote = Some(busy);
	let viewer = whep::accept(&net.server, request).await.unwrap();
	let _second = publish("second", busy).await.unwrap();

	// Fill the rest with distinct sources, then force one eviction.
	let mux = net.server.mux();
	let _others: Vec<_> = (3..=MAX_PENDING)
		.map(|i| {
			mux.register(None, Some(Ipv4Addr::from(0xc000_0200 + i as u32).into()))
				.unwrap()
		})
		.collect();
	assert!(matches!(viewer.run().await, Err(Error::SessionLimit)));
}

/// Changes to a source's oldest and newest pending offers both update the eviction order.
/// Equal counts give way in registration order, even after a previous eviction.
#[tokio::test]
async fn pending_ties_follow_the_oldest_remaining_offer() {
	let mux = mux().await;
	let (a, b) = (Some("192.0.2.1"), Some("192.0.2.2"));
	let connected = Session::new(&mux, a);
	let mut first = Session::new(&mux, b);
	let mut second = Session::new(&mux, a);
	let mut third = Session::new(&mux, b);
	let cancelled = Session::new(&mux, b);
	let _fourth = Session::new(&mux, a);
	assert!(connected.connect());
	drop(cancelled);

	let evict = || mux.registry.lock().unwrap().evict();
	evict();
	assert!(!first.live() && second.live() && third.live());
	evict();
	assert!(!second.live() && third.live());
	evict();
	assert!(!third.live());
}
