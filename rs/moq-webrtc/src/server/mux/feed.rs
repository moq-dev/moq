//! A fed mux over an in-memory port: a session connects through it, pins the pair its
//! ICE selected, follows ICE to another pair, and ends with the feed.

use std::time::Duration;

use kio::clock::Instant;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Input, Output, Rtc};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::*;
use crate::ice::{Agent, Socket};

const SHARED: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)), 443);
/// The peer's preferred host candidate, added first.
const PREFERRED: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 7)), 5000);
const FALLBACK: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 8)), 5000);

/// A datagram between the two ends: its contents, source, and destination.
type Wire = (Vec<u8>, SocketAddr, SocketAddr);

/// What both ends of the in-memory network share.
#[derive(Clone, Default)]
struct Net {
	/// A peer address the network drops everything to and from.
	blocked: Arc<Mutex<Option<SocketAddr>>>,
	/// The remotes pinned to WebRTC, one entry per live pin.
	pins: Arc<Mutex<Vec<SocketAddr>>>,
}

impl Net {
	fn blocks(&self, addr: SocketAddr) -> bool {
		*self.blocked.lock().unwrap() == Some(addr)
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
		if !self.net.blocks(dst) {
			let _ = self.peer.send((transmit.contents.to_vec(), SHARED, dst));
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
}

impl Peer {
	fn handle(&mut self, input: Input<'_>) {
		self.rtc.handle_input(input).unwrap();
		loop {
			match self.rtc.poll_output().unwrap() {
				Output::Timeout(timeout) => break self.timeout = Instant::from_std(timeout),
				Output::Transmit(transmit) if !self.net.blocks(transmit.source) => {
					let datagram = (
						Bytes::from(transmit.contents.to_vec()),
						transmit.source,
						Some(SHARED.ip()),
					);
					if let Some(server) = &self.server {
						let _ = server.send(datagram);
					}
				}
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
}

impl Harness {
	fn new() -> Self {
		let net = Net::default();
		let (server, inbox) = unbounded_channel();
		let (to_peer, peer_inbox) = unbounded_channel();
		let port = Arc::new(Port {
			net: net.clone(),
			inbox: Mutex::new(inbox),
			peer: to_peer,
		});
		let mux = Mux::fed(port, SHARED, &[]).unwrap();
		assert_eq!(mux.candidates(), [SHARED]);
		let (creds, inbound, registration) = mux.register().unwrap();

		let now = Instant::now().into_std();
		let mut answerer = crate::session::rtc_config().set_local_ice_credentials(creds).build(now);
		answerer.add_local_candidate(Candidate::host(SHARED, "udp").unwrap());
		let mut offerer = crate::session::rtc_config().build(now);
		for local in [PREFERRED, FALLBACK] {
			offerer.add_local_candidate(Candidate::host(local, "udp").unwrap());
		}
		let mut api = offerer.sdp_api();
		let mid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
		let (offer, pending) = api.apply().unwrap();
		let answer = answerer.sdp_api().accept_offer(offer).unwrap();
		offerer.sdp_api().accept_answer(pending, answer).unwrap();

		let socket = Socket::new(mux.socket(), mux.candidates().to_vec(), inbound).unwrap();
		let session = Agent::new(answerer, socket).unwrap();
		let mut peer = Peer {
			rtc: offerer,
			timeout: Instant::now(),
			inbox: peer_inbox,
			server: Some(server),
			net: net.clone(),
		};
		peer.handle(Input::Timeout(now));
		Self {
			mux,
			session,
			registration,
			mid,
			peer,
			net,
		}
	}

	/// Drive both ends until `done`, the session sending a frame every 20 ms once
	/// connected, since only DTLS and media reveal the pair it sends on.
	async fn until(&mut self, done: impl Fn(&Self) -> bool) {
		let run = async {
			let mut frames = 0;
			let mut tick = kio::clock::interval(Duration::from_millis(20));
			while !done(self) {
				tokio::select! {
					event = self.session.drive() => { event.unwrap(); }
					Some((data, src, dst)) = self.peer.inbox.recv() => {
						let receive = Receive::new(Protocol::Udp, src, dst, &data).unwrap();
						self.peer.handle(Input::Receive(Instant::now().into_std(), receive));
					}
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
		kio::clock::timeout(Duration::from_secs(10), run)
			.await
			.expect("the fed session got there");
	}
}

/// A fed session completes ICE and DTLS through the shared port, pins the remote its
/// ICE selected, moves the pin when ICE moves to a better pair, and releases it on close.
#[tokio::test(start_paused = true)]
async fn a_fed_session_pins_the_pair_ice_selected() {
	let mut fed = Harness::new();
	*fed.net.blocked.lock().unwrap() = Some(PREFERRED);
	fed.until(|fed| fed.session.rtc().is_connected() && fed.peer.rtc.is_connected() && fed.session.pinned().is_some())
		.await;
	assert_eq!(fed.net.pins(), [FALLBACK], "the only reachable pair was not pinned");

	// The preferred candidate comes up: the peer, controlling, nominates it.
	*fed.net.blocked.lock().unwrap() = None;
	fed.until(|fed| fed.session.pinned() == Some(PREFERRED)).await;
	assert_eq!(fed.net.pins(), [PREFERRED], "the pair ICE left stayed pinned");

	let Harness {
		session, registration, ..
	} = fed;
	drop((session, registration));
	assert!(fed.net.pins().is_empty(), "the closed session kept its pin");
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
	assert!(fed.mux.register().is_err(), "an ended feed took a session");
}
