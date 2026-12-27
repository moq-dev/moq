//! How many control streams of a kind one session may hold open.

use super::*;
use crate::coding::Reader;
use crate::model::ProduceTest as _;
use crate::session::{MAX_AUTH_STREAMS, MAX_DISCOVERY_STREAMS};

struct Peer {
	publisher: Publisher,
	transport: Transport,
	version: Version,
	_origin: origin::Producer,
	_route: crate::AnnounceProducer,
}

impl Peer {
	fn new(version: Version) -> Self {
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let origin = Hop::new(1).unwrap().produce();
		let _route = origin.announce("room/cam", origin::RouteInfo::new()).unwrap();
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			link: None,
			probe: lite::ProbeLevel::Report,
			runtime: crate::clock::sim(),
			session: Transport::new(local),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: crate::NodeId::TEST_PEER,
			auth: crate::auth::Link::new(version.has_auth()),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			ranges: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		Self {
			publisher,
			transport: Transport::new(peer),
			version,
			_origin: origin,
			_route,
		}
	}

	async fn open<M: for<'a> lite::Message<'a>>(
		&mut self,
		kind: lite::ControlType,
		msg: &M,
	) -> Stream<Transport, Version> {
		let mut stream = Stream::open(&self.transport, self.version).await.unwrap();
		stream.writer.buffer(&kind).unwrap();
		stream.writer.buffer(msg).unwrap();
		assert!(stream.writer.poll_flush(&kio::Waiter::noop()).is_ready());
		self.turn();
		kio::clock::sim::yield_now().await;
		stream
	}

	/// Serve what the peer has sent so far.
	fn turn(&mut self) {
		for _ in 0..4 {
			assert!(self.publisher.poll(&kio::Waiter::noop()).is_pending());
		}
	}
}

/// The next message on `stream`, which must have been answered already.
fn next<M: for<'a> crate::coding::Decode<'a, Version> + std::fmt::Debug>(
	reader: &mut Reader<<Transport as crate::transport::poll::Session>::RecvStream, Version>,
) -> Received<M> {
	match reader.poll_recv(&kio::Waiter::noop()) {
		Poll::Ready(msg) => msg,
		Poll::Pending => panic!("nothing arrived"),
	}
}

fn watch(prefix: &'static str) -> lite::AnnounceRequest {
	lite::AnnounceRequest {
		prefix: crate::Path::from_static(prefix),
		exclude_hop: Hop::UNKNOWN,
	}
}

/// Released moq-lite-06 clients open a stream per watch, repeats included, so each is answered
/// in full while the origin keeps one cursor for them all.
#[kio::test]
async fn repeated_watches_share_one_cursor() {
	for version in [Version::Lite04, Version::Lite05, Version::Lite06] {
		let mut peer = Peer::new(version);
		let mut streams = Vec::new();
		for _ in 0..50 {
			streams.push(peer.open(lite::ControlType::Announce, &watch("room")).await);
		}
		assert_eq!(peer.publisher.shared.feeds.len(), 1, "{version}");
		for stream in &mut streams {
			if version.has_announce_ok() {
				let Received::Message(ok) = next::<lite::AnnounceOk>(&mut stream.reader) else {
					panic!("not answered");
				};
				assert_eq!(ok.active, 1, "{version}");
			}
			let Received::Message(announced) = next::<lite::AnnounceBroadcast>(&mut stream.reader) else {
				panic!("not announced");
			};
			let lite::AnnounceBroadcast::Active { suffix, .. } = announced else {
				panic!("unexpected {announced:?}");
			};
			assert_eq!(
				suffix,
				lite::PathRef::literal(crate::Path::from_static("cam")),
				"{version}"
			);
		}
		streams.clear();
		peer.turn();
		assert_eq!(peer.publisher.shared.feeds.len(), 0, "{version}");
	}
}

#[kio::test]
async fn an_announce_stream_past_the_cap_is_reset_alone() {
	let mut peer = Peer::new(Version::Lite06);
	let mut streams = Vec::new();
	for _ in 0..MAX_DISCOVERY_STREAMS {
		streams.push(peer.open(lite::ControlType::Announce, &watch("room")).await);
	}
	let mut over = peer.open(lite::ControlType::Announce, &watch("room")).await;
	let Received::Reset(err, _) = next::<lite::AnnounceOk>(&mut over.reader) else {
		panic!("served past the cap");
	};
	assert_eq!(err.stream(), Some(&StreamError::NotSupported));
	let Poll::Ready(Err(err)) = over.writer.poll_closed(&kio::Waiter::noop()) else {
		panic!("the request's half was not stopped");
	};
	assert_eq!(err.stream(), Some(&StreamError::NotSupported));

	// The rest are served still, and one leaving frees its place.
	let last = &mut streams.last_mut().unwrap().reader;
	assert!(matches!(next::<lite::AnnounceOk>(last), Received::Message(_)));
	streams.pop();
	peer.turn();
	let mut again = peer.open(lite::ControlType::Announce, &watch("room")).await;
	assert!(matches!(
		next::<lite::AnnounceOk>(&mut again.reader),
		Received::Message(_)
	));
}

/// A token past the cap is refused undecided, without anyone verifying it, so its presenter
/// tries again once another is withdrawn.
#[kio::test]
async fn a_token_past_the_cap_is_refused_undecided() {
	let mut peer = Peer::new(Version::Lite07);
	let mut requests = peer.publisher.shared.auth.handle().requests();
	let token = |token: &'static [u8]| lite::Auth {
		token: bytes::Bytes::from_static(token),
	};
	let mut streams = Vec::new();
	for _ in 0..MAX_AUTH_STREAMS {
		streams.push(peer.open(lite::ControlType::Auth, &token(b"token")).await);
	}
	let mut held = Vec::new();
	while let Poll::Ready(Some(request)) = requests.poll_next(&kio::Waiter::noop()) {
		held.push(request);
	}
	assert_eq!(held.len(), MAX_AUTH_STREAMS);

	let mut over = peer.open(lite::ControlType::Auth, &token(b"over")).await;
	let Received::Message(lite::AuthReply::Error(refused)) = next(&mut over.reader) else {
		panic!("not refused");
	};
	assert_eq!(refused.code, SessionError::TooManyRequests.to_code());
	assert!(matches!(next::<lite::AuthReply>(&mut over.reader), Received::Ended));
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending());

	streams.pop();
	peer.turn();
	let _again = peer.open(lite::ControlType::Auth, &token(b"again")).await;
	assert!(requests.poll_next(&kio::Waiter::noop()).is_ready());
}

#[kio::test]
async fn a_second_probe_stream_ends_the_first() {
	let mut peer = Peer::new(Version::Lite06);
	let target = |bps| lite::Probe {
		bitrate: Some(bps),
		rtt: None,
	};
	let mut first = peer.open(lite::ControlType::Probe, &target(1_000)).await;
	let current = peer.publisher.peer_target();
	assert_eq!(current.read().as_bps(), 1_000);
	let mut second = Stream::open(&peer.transport, peer.version).await.unwrap();
	second.writer.buffer(&lite::ControlType::Probe).unwrap();
	assert!(second.writer.poll_flush(&kio::Waiter::noop()).is_ready());
	peer.turn();
	assert_eq!(current.read().as_bps(), 0, "the first stream's target outlived it");
	second.writer.buffer(&target(2_000)).unwrap();
	assert!(second.writer.poll_flush(&kio::Waiter::noop()).is_ready());
	peer.turn();
	assert_eq!(current.read().as_bps(), 2_000);
	loop {
		match next::<lite::Probe>(&mut first.reader) {
			Received::Message(_) => continue,
			Received::Reset(err, _) => break assert_eq!(err.stream(), Some(&StreamError::Cancel)),
			_ => panic!("the first stream was not reset"),
		}
	}

	let _closing = second.writer.closing().unwrap();
	peer.turn();
	assert_eq!(current.read().as_bps(), 0);
}
