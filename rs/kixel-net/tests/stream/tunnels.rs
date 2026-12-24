use bytes::Bytes;
use kio::clock::{now, sim};
use kixel_net::{
	link::ResetCode,
	stream::{Error, Metadata, RefuseCode},
	transport::{
		memory,
		poll::{RecvStream as _, SendStream as _},
	},
};

use crate::support::*;

/// A client, two relays, and an acceptor behind the second.
struct Chain {
	client: End,
	client_switch: kixel_net::stream::Switch,
	switch: kixel_net::stream::Switch,
	acceptor: End,
	/// Relay A's end of the link between the two.
	between: End,
	_held: Vec<End>,
}

async fn chain(limits: kixel_net::stream::Limits) -> Chain {
	let (edge, a, b, far) = (end(), relay(1), relay(2), end());
	let (client, entry) = connect(
		Side::client(&edge).limits(limits),
		Side::serving(&a, who("alice")).limits(limits),
	)
	.await;
	let (between, across) = connect(Side::mesh(&a).limits(limits), Side::mesh(&b).limits(limits)).await;
	let (acceptor, exit) = connect(
		Side::client(&far).limits(limits),
		Side::serving(&b, who("bob")).limits(limits),
	)
	.await;
	Chain {
		client,
		client_switch: edge,
		switch: far,
		acceptor,
		between,
		_held: vec![entry, across, exit],
	}
}

/// Bytes, both half-closes, and everything the acceptor is told cross two relays.
#[test]
fn a_tunnel_crosses_two_relays() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		let mut near = net
			.client
			.port
			.dial(dial("svc/shell/1").with_protocol("ssh-2.0"))
			.unwrap();
		write(&mut near.send, "hello").await;
		let mut incoming = acceptor.accept().await;
		assert_eq!(incoming.path(), &path("svc/shell/1"));
		assert_eq!(incoming.prefix(), &path("svc"));
		assert_eq!(incoming.protocol(), "ssh-2.0");
		assert_eq!(incoming.metadata(), &who("alice"), "relay A's word, which B passes on");
		assert_eq!(read(incoming.recv(), 5).await, "hello");

		let (mut send, mut recv) = incoming.accept();
		write(&mut send, "hi").await;
		let mut back = near.answer.accepted().await.unwrap();
		assert!(net.client.port.poll_idle(&kio::Waiter::noop()).is_pending());
		assert_eq!(read(&mut back, 2).await, "hi");

		// One way ends, and the other goes on.
		near.send.finish().unwrap();
		assert_eq!(read_all(&mut recv).await.unwrap(), b"");
		write(&mut send, "bye").await;
		send.finish().unwrap();
		assert_eq!(read_all(&mut back).await.unwrap(), b"bye");
		settle().await;
		net.client.port.idle().await;
	});
}

/// The dial, the request, the answer, and the reply take one round trip end to end.
#[test]
fn a_reply_takes_one_round_trip() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let _echo = echo(accept(&net.switch, "svc"));
		settle().await;

		let start = now();
		let mut near = net.client.port.dial(dial("svc")).unwrap();
		write(&mut near.send, "ping").await;
		let mut back = near.answer.accepted().await.unwrap();
		assert_eq!(read(&mut back, 4).await, "ping");
		assert_eq!(now().saturating_duration_since(start), HOP * 6);
	});
}

/// A dial, its request, and the reply cross a link nobody has heard back on yet.
#[test]
fn a_dial_leaves_in_the_first_flight() {
	sim::run(async {
		let (edge, a, far) = (end(), relay(1), end());
		let _acceptor = connect(Side::client(&far), Side::serving(&a, who("bob"))).await;
		let _echo = echo(accept(&far, "svc"));
		settle().await;

		let (near, far) = kixel_net::transport::memory::pair({
			let mut config = kixel_net::transport::memory::Config::default();
			config.latency = HOP;
			config
		});
		let start = now();
		let client = Side::client(&edge).dialing(near);
		let mut tunnel = client.port.dial(dial("svc")).unwrap();
		write(&mut tunnel.send, "ping").await;
		let _entry = Side::serving(&a, who("alice")).listening(far).await;
		let mut back = tunnel.answer.accepted().await.unwrap();
		assert_eq!(read(&mut back, 4).await, "ping");
		assert_eq!(now().saturating_duration_since(start), HOP * 4);
	});
}

/// An acceptor may read more than every buffer on the way holds before it answers.
#[test]
fn a_first_flight_outgrows_every_buffer() {
	sim::run(async {
		let net = chain(limits(8, 1000)).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		let mut near = net.client.port.dial(dial("svc")).unwrap();
		let mut send = near.send;
		let writing = sim::spawn(async move {
			write_all(&mut send, Bytes::from(vec![7; 10_000_000])).await.unwrap();
			send.finish().unwrap();
		});
		let mut incoming = acceptor.accept().await;
		assert_eq!(read_all(incoming.recv()).await.unwrap(), vec![7; 10_000_000]);
		writing.await.unwrap();
		let _held = incoming.accept();
		near.answer.accepted().await.unwrap();
	});
}

/// Whatever the acceptor refuses with reaches the dialer, even a code nothing here knows.
#[test]
fn a_refusal_crosses_with_its_code() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		for code in [
			RefuseCode::NO_CAPACITY,
			RefuseCode::UNSUPPORTED_PROTOCOL,
			RefuseCode(0x3f),
			RefuseCode(u32::MAX),
		] {
			let mut near = net.client.port.dial(dial("svc")).unwrap();
			acceptor.accept().await.refuse(code);
			assert_eq!(near.answer.accepted().await.unwrap_err(), Error::Refused(code));
			// It hears so too if it only writes.
			assert!(matches!(near.send.closed().await, Err(Error::Stopped(_))));
		}

		let mut near = net.client.port.dial(dial("svc")).unwrap();
		drop(acceptor.accept().await);
		assert_eq!(
			near.answer.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::REFUSED)
		);

		let mut near = net.client.port.dial(dial("elsewhere")).unwrap();
		assert_eq!(
			near.answer.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::UNROUTABLE)
		);
	});
}

/// Once accepted, each way fails with the code the far end gave it, apart from the other.
#[test]
fn resets_and_stops_cross_with_their_codes() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		let mut near = net.client.port.dial(dial("svc")).unwrap();
		let (mut send, mut recv) = acceptor.accept().await.accept();
		let mut back = near.answer.accepted().await.unwrap();

		near.send.reset(77);
		assert_eq!(
			recv.read_chunk(1).await.unwrap_err(),
			Error::Reset(ResetCode(77)),
			"the dialer's reset"
		);
		write(&mut send, "still here").await;
		assert_eq!(read(&mut back, 10).await, "still here");
		back.stop(78);
		assert_eq!(send.closed().await.unwrap_err(), Error::Stopped(ResetCode(78)));

		let mut near = net.client.port.dial(dial("svc")).unwrap();
		let (mut send, mut recv) = acceptor.accept().await.accept();
		let mut back = near.answer.accepted().await.unwrap();
		send.reset(79);
		assert_eq!(back.read_chunk(1).await.unwrap_err(), Error::Reset(ResetCode(79)));
		recv.stop(80);
		assert_eq!(near.send.closed().await.unwrap_err(), Error::Stopped(ResetCode(80)));
	});
}

/// An end that sends nothing may let go of its sending half at once. The dial and the answer
/// arrive all the same, and the other way stays open.
#[test]
fn a_reset_never_overtakes_the_dial_or_its_answer() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		let near = net.client.port.dial(dial("svc")).unwrap();
		let (mut send, mut answer) = (near.send, near.answer);
		drop(send);
		let (mut far, mut recv) = acceptor.accept().await.accept();
		assert!(matches!(recv.read_chunk(1).await, Err(Error::Reset(_))));
		write(&mut far, "reply").await;
		assert_eq!(read(&mut answer.accepted().await.unwrap(), 5).await, "reply");

		(send, answer) = {
			let near = net.client.port.dial(dial("svc")).unwrap();
			(near.send, near.answer)
		};
		let (far, mut recv) = acceptor.accept().await.accept();
		drop(far);
		assert!(matches!(
			answer.accepted().await.unwrap().read_chunk(1).await,
			Err(Error::Reset(_))
		));
		write(&mut send, "request").await;
		assert_eq!(read(&mut recv, 7).await, "request");
	});
}

/// A dialer that lets go before the answer takes the whole tunnel with it.
#[test]
fn hanging_up_reaches_an_acceptor_that_has_not_answered() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		// With no link between, and then over two.
		let here = net.switch.dial(&dial("svc")).await.unwrap();
		let far = net.client.port.dial(dial("svc")).unwrap();
		for near in [here, far] {
			let mut incoming = acceptor.accept().await;
			let near_send = near.send;
			drop(near.answer);
			assert!(matches!(incoming.recv().read_chunk(1).await, Err(Error::Reset(_))));
			let (send, _recv) = incoming.accept();
			assert!(matches!(send.closed().await, Err(Error::Stopped(_))));
			assert!(matches!(near_send.closed().await, Err(Error::Stopped(_))));
		}
	});
}

/// A reader that stops holds its sender back by flow control, and nobody else on the same links.
#[test]
fn a_slow_tunnel_holds_back_only_itself() {
	sim::run(async {
		let net = chain(limits(64, 4096)).await;
		let acceptor = accept(&net.switch, "slow");
		let _echo = echo(accept(&net.switch, "fast"));
		settle().await;

		let mut stuck = Vec::new();
		for _ in 0..16 {
			let near = net.client.port.dial(dial("slow")).unwrap();
			let mut send = near.send;
			let writing = sim::spawn(async move { write_all(&mut send, Bytes::from(vec![1; 50_000_000])).await });
			stuck.push((near.answer, writing, acceptor.accept().await.accept()));
		}
		settle().await;
		assert!(stuck.iter().all(|(_, writing, _)| !writing.is_finished()));

		for _ in 0..10 {
			let start = now();
			let mut near = net.client.port.dial(dial("fast")).unwrap();
			write(&mut near.send, "ping").await;
			let mut back = near.answer.accepted().await.unwrap();
			assert_eq!(read(&mut back, 4).await, "ping");
			assert_eq!(now().saturating_duration_since(start), HOP * 6);
		}
	});
}

/// Losing any link on the way resets both ends.
#[test]
fn losing_a_link_resets_the_tunnels_over_it() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let acceptor = accept(&net.switch, "svc");
		settle().await;

		let mut near = net.client.port.dial(dial("svc")).unwrap();
		let (send, mut recv) = acceptor.accept().await.accept();
		let mut back = near.answer.accepted().await.unwrap();
		let mut waiting = net.client.port.dial(dial("svc")).unwrap();
		let _unanswered = acceptor.accept().await;
		net.between.link.close(kixel_net::link::CloseCode::NO_ERROR, "");

		let lost = Error::Reset(ResetCode::SESSION_CLOSED);
		assert_eq!(back.read_chunk(1).await.unwrap_err(), lost);
		assert_eq!(recv.read_chunk(1).await.unwrap_err(), lost);
		assert_eq!(
			send.closed().await.unwrap_err(),
			Error::Stopped(ResetCode::SESSION_CLOSED)
		);
		assert_eq!(waiting.answer.accepted().await.unwrap_err(), lost);
		drop(net.acceptor);
	});
}

/// A reply that arrived whole is read whole, however the link it came over ended since.
#[test]
fn a_finished_reply_outlives_its_link() {
	sim::run(async {
		let (edge, a, b) = (end(), relay(1), relay(2));
		let mut slow = memory::Config::default();
		slow.latency = HOP;
		slow.stream_buffer = 1024;
		let (client, _entry) = connect_over(slow, Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let (between, _across) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let acceptor = accept(&b, "svc");
		settle().await;

		// More than the dialer's end takes before it is read, so the first relay holds the rest.
		let reply = vec![7; 300_000];
		let mut near = client.port.dial(dial("svc")).unwrap();
		let (mut send, _recv) = acceptor.accept().await.accept();
		write_all(&mut send, reply.clone().into()).await.unwrap();
		send.finish().unwrap();
		settle().await;
		between.link.close(kixel_net::link::CloseCode::NO_ERROR, "");
		settle().await;

		// The dialer has yet to finish its own side, which is lost.
		assert_eq!(
			near.send.closed().await.unwrap_err(),
			Error::Stopped(ResetCode::SESSION_CLOSED)
		);
		let mut back = near.answer.accepted().await.unwrap();
		assert_eq!(read_all(&mut back).await.unwrap(), reply);
	});
}

/// A link is busy from the moment a tunnel is dialed over it until the last one ends, and heard
/// what the peer held at first once it says so.
#[test]
fn a_port_knows_what_closing_its_link_costs() {
	sim::run(async {
		let (a, b) = (relay(1), relay(2));
		let _echo = echo(accept(&b, "svc"));
		let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let idle = || near.port.poll_idle(&kio::Waiter::noop()).is_ready();
		assert!(idle());
		assert!(near.port.poll_synced(&kio::Waiter::noop()).is_pending());
		near.port.synced().await;
		let mut tunnel = a.dial(&dial("svc")).await.expect("synced without the claim");
		assert!(!idle(), "a dial on its way is not counted");
		tunnel.answer.accepted().await.unwrap();
		assert!(!idle());
		drop(tunnel);
		near.port.idle().await;
	});
}

/// A link stays busy until the peer has the end of what a tunnel sent, so closing an idle one cuts
/// nothing short.
#[test]
fn an_idle_link_has_delivered_every_tunnel() {
	sim::run(async {
		let (a, b) = (relay(1), relay(2));
		let acceptor = accept(&b, "svc");
		let (_near, far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		settle().await;

		let mut near = a.dial(&dial("svc")).await.unwrap();
		near.send.finish().unwrap();
		let (mut send, mut recv) = acceptor.accept().await.accept();
		assert!(read_all(&mut recv).await.unwrap().is_empty());
		let mut back = near.answer.accepted().await.unwrap();
		let reply = vec![7; 10_000];
		write_all(&mut send, reply.clone().into()).await.unwrap();
		send.finish().unwrap();
		far.port.idle().await;
		far.link.close(kixel_net::link::CloseCode::NO_ERROR, "");
		assert_eq!(read_all(&mut back).await.unwrap(), reply);

		// A refusal is delivered as well.
		let (_near, far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		settle().await;
		let mut near = a.dial(&dial("svc")).await.unwrap();
		acceptor.accept().await.refuse(RefuseCode::NO_CAPACITY);
		far.port.idle().await;
		far.link.close(kixel_net::link::CloseCode::NO_ERROR, "");
		assert_eq!(
			near.answer.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::NO_CAPACITY)
		);
	});
}

/// A link that closes before the peer has the end of a tunnel is idle all the same.
#[test]
fn a_closed_link_is_idle() {
	sim::run(async {
		let (a, b) = (relay(1), relay(2));
		let acceptor = accept(&b, "svc");
		let (_near, far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		settle().await;

		let _refused = a.dial(&dial("svc")).await.unwrap();
		acceptor.accept().await.refuse(RefuseCode::NO_CAPACITY);
		kio::clock::sleep(HOP / 2).await;
		assert!(far.port.poll_idle(&kio::Waiter::noop()).is_pending());
		far.link.close(kixel_net::link::CloseCode::NO_ERROR, "");
		far.port.idle().await;
	});
}

/// A tunnel that ended makes room at once, though its end is still on the way to the dialer.
#[test]
fn a_finished_tunnel_leaves_its_room() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let (client, _entry) = connect(
			Side::client(&edge),
			Side::serving(&a, Metadata::default()).limits(limits(1, 1024)),
		)
		.await;
		let acceptor = accept(&a, "svc");
		let mut first = client.port.dial(dial("svc")).unwrap();
		first.send.finish().unwrap();
		let (mut send, mut recv) = acceptor.accept().await.accept();
		assert!(read_all(&mut recv).await.unwrap().is_empty());
		let _back = first.answer.accepted().await.unwrap();

		// It gets there after the relay finished the first, and before the dialer can know.
		let mut second = client.port.dial(dial("svc")).unwrap();
		kio::clock::sleep(HOP / 2).await;
		send.finish().unwrap();
		let _held = acceptor.accept().await.accept();
		second.answer.accepted().await.unwrap();
	});
}

/// Tunnels toward a peer are bounded too, since what it sends on them fills the same window.
#[test]
fn tunnels_toward_a_peer_past_the_limit_are_refused() {
	sim::run(async {
		let (a, far) = (relay(1), end());
		let acceptor = accept(&far, "svc");
		let (_acceptor, _entry) = connect(
			Side::client(&far),
			Side::serving(&a, Metadata::default()).limits(limits(2, 1024)),
		)
		.await;
		settle().await;

		let mut open = Vec::new();
		for _ in 0..2 {
			let mut near = a.dial(&dial("svc")).await.unwrap();
			let held = acceptor.accept().await.accept();
			let back = near.answer.accepted().await.unwrap();
			open.push((near.send, back, held));
		}
		let mut third = a.dial(&dial("svc")).await.unwrap();
		assert_eq!(
			third.answer.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::NO_CAPACITY)
		);

		open.pop();
		settle().await;
		let mut fourth = a.dial(&dial("svc")).await.unwrap();
		let _held = acceptor.accept().await.accept();
		fourth.answer.accepted().await.unwrap();
	});
}

/// One past the limit is refused at once, and one that ends makes room.
#[test]
fn tunnels_past_the_limit_are_refused() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let (client, _entry) = connect(
			Side::client(&edge),
			Side::serving(&a, Metadata::default()).limits(limits(2, 1024)),
		)
		.await;
		let acceptor = accept(&a, "svc");

		let mut first = client.port.dial(dial("svc")).unwrap();
		let mut second = client.port.dial(dial("svc")).unwrap();
		let held = acceptor.accept().await.accept();
		let _held = acceptor.accept().await.accept();
		let back = first.answer.accepted().await.unwrap();
		second.answer.accepted().await.unwrap();
		let mut third = client.port.dial(dial("svc")).unwrap();
		assert_eq!(
			third.answer.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::NO_CAPACITY)
		);

		drop((first.send, back, held));
		settle().await;
		let mut fourth = client.port.dial(dial("svc")).unwrap();
		let _held = acceptor.accept().await.accept();
		fourth.answer.accepted().await.unwrap();
	});
}

/// A relay may dial and accept for itself, and says who for its own dials.
#[test]
fn a_relay_dials_and_accepts_for_itself() {
	sim::run(async {
		let (a, b) = (relay(1), relay(2));
		let _links = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let acceptor = accept(&b, "svc");
		settle().await;

		let mut near = a.dial(&dial("svc").with_metadata(who("relay a"))).await.unwrap();
		let incoming = acceptor.accept().await;
		assert_eq!(incoming.metadata(), &who("relay a"));
		let _held = incoming.accept();
		near.answer.accepted().await.unwrap();

		// Without a link in between, too.
		let mut near = b.dial(&dial("svc")).await.unwrap();
		let incoming = acceptor.accept().await;
		assert_eq!(incoming.metadata(), &Metadata::default());
		let _held = incoming.accept();
		near.answer.accepted().await.unwrap();

		drop(acceptor);
		assert_eq!(
			b.dial(&dial("svc")).await.unwrap_err(),
			Error::Refused(RefuseCode::UNROUTABLE)
		);
	});
}

/// Dialers that hang up before anyone takes their tunnels leave a bounded pile behind, past which
/// one more is told there is no room.
#[test]
fn hanging_up_leaves_a_bounded_backlog() {
	const BACKLOG: usize = 1024;
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let one = limits(1, 1000);
		let (client, _entry) = connect(
			Side::client(&edge).limits(one),
			Side::serving(&a, who("alice")).limits(one),
		)
		.await;
		let acceptor = accept(&a, "svc");
		settle().await;
		let mut refused = 0;
		for _ in 0..BACKLOG + 50 {
			let mut near = client.port.dial(dial("svc")).unwrap();
			kio::clock::sleep(HOP * 4).await;
			match near.answer.poll_accepted(&kio::Waiter::noop()) {
				std::task::Poll::Pending => {}
				std::task::Poll::Ready(answer) => {
					assert_eq!(answer.unwrap_err(), Error::Refused(RefuseCode::NO_CAPACITY));
					refused += 1;
				}
			}
			drop(near);
			kio::clock::sleep(HOP * 4).await;
		}
		assert_eq!(refused, 50);

		let mut held = 0;
		while acceptor.poll_accept(&kio::Waiter::noop()).is_ready() {
			held += 1;
		}
		assert_eq!(held, BACKLOG);
		let mut near = client.port.dial(dial("svc")).unwrap();
		let _taken = acceptor.accept().await.accept();
		near.answer.accepted().await.unwrap();
	});
}

/// Attaching a link again is refused, and the first attachment carries on.
#[test]
fn a_second_attachment_leaves_the_first() {
	sim::run(async {
		let net = chain(Default::default()).await;
		let _echo = echo(accept(&net.switch, "svc"));
		settle().await;
		let service = net.acceptor.link.service(kixel_net::link::Service::Stream).unwrap();
		let config = kixel_net::stream::Config::new(kixel_net::stream::Role::Client);
		assert!(net.switch.attach(&service, config, now()).is_err());

		// It leaves by the switch, which finds the link by what is attached.
		let exit = accept(&net.client_switch, "back");
		settle().await;
		let mut near = net.switch.dial(&dial("back")).await.unwrap();
		let _taken = exit.accept().await.accept();
		near.answer.accepted().await.unwrap();
	});
}
