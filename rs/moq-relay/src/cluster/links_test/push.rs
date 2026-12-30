//! Tracks pushed through whole relays, beside the sessions and tunnels of the same links.

use moq_net::{
	Timestamp, frame, group,
	link::push::{self, Listener, Offer, Publish, Subscriber, Tune},
	track::{self, Order},
};
use moq_tokio::quic::driver::sim::Bottleneck;

use super::*;

/// A grant of pushes alone.
fn pushes(push: &[&str], listen: &[&str]) -> moq_auth::Grant {
	let mut grant = moq_auth::Grant::new(Prefixes::new(), Prefixes::new());
	grant.push = prefixes(push);
	grant.listen = prefixes(listen);
	grant
}

/// A client's end of a link that pushes and listens.
pub(super) struct Pusher {
	link: moq_tokio::link::Link,
	switch: push::Switch,
	port: push::Port,
	_client: moq_tokio::Client,
}

impl Net {
	pub(super) async fn pusher(&mut self, relay: &Relay, token: &str) -> Pusher {
		self.pusher_as(relay, token, Role::Client).await
	}

	/// One that is `role` to the relay by its own account.
	async fn pusher_as(&mut self, relay: &Relay, token: &str, role: Role) -> Pusher {
		let mut config = moq_tokio::client::Config::default();
		config.connect.tls.insecure = Some(true);
		let host = self.host();
		config.sim = Some(moq_tokio::client::Sim::Host(self.network.host(host)));
		let client = config.init().unwrap();
		let url: url::Url = format!("moqt://{}/", relay.addr).parse().unwrap();
		let dialed = client.link(url, Default::default()).await.unwrap();
		let (switch, timers) = push::Switch::new(None, kio::clock::now());
		sim::spawn(async move { match timers.run().await {} });
		let config = link::Config::new()
			.with_grant(Grant::all())
			.with_service(Service::MoqPush, Attach::new(switch.node().clone()))
			.with_credential(link::Credential::new(token.to_owned()).unwrap());
		let link = dialed.start(config).unwrap();
		let (port, driver) = switch.attach(&link, role, push::Limits::default()).unwrap();
		sim::spawn(driver.run());
		link.peer().await.expect("refused");
		Pusher {
			link,
			switch,
			port,
			_client: client,
		}
	}

	/// Slow what `relay` sends the client on `host`, or hears from it.
	fn slow(&self, relay: &Relay, host: IpAddr, set: impl Fn(&mut moq_tokio::quic::driver::sim::Path)) {
		for port in 49152..49160 {
			let client = SocketAddr::new(host, port);
			self.network.path(client, relay.addr, &set);
			self.network.path(relay.addr, client, &set);
		}
	}
}

impl Pusher {
	pub(super) fn listen(&self, prefix: &str) -> Listener {
		self.switch.listen(push::Claim::new(path(prefix))).unwrap()
	}

	pub(super) fn push(&self, at: &str, track: &track::Producer) -> Publish {
		let offer = Offer::new(path(at), track.name());
		self.port.publish(offer, track).unwrap()
	}

	/// Why a push to `at` fails.
	pub(super) async fn refused(&self, at: &str) -> push::RefuseCode {
		match self.push(at, &source("t", 0)).closed().await {
			Err(push::Error::Refused(code)) => code,
			other => panic!("{at}: {other:?}"),
		}
	}
}

pub(super) fn source(name: &str, priority: i8) -> track::Producer {
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_priority(priority)
		.with_max_age(None);
	let broadcast = moq_net::broadcast::Info::new().produce();
	broadcast.create_track(name, info).unwrap()
}

/// Append a group of `bytes` at `ms`.
fn append(track: &track::Producer, ms: u64, bytes: usize) {
	let at = Timestamp::from_millis(ms).unwrap();
	let frame = frame::Frame::new(at, vec![ms as u8; bytes]);
	track.append_group(frame).unwrap().finish().unwrap();
}

/// Everything, in order.
fn all() -> Tune {
	Tune::default().with_max_delay(None).with_order(Order::Ascending)
}

async fn whole(group: &mut group::Consumer) -> Result<usize, moq_net::Error> {
	let mut bytes = 0;
	while let Some(frame) = group.read_frame().await? {
		bytes += frame.payload.len();
	}
	Ok(bytes)
}

/// The next group's start, once all of it came.
async fn next(track: &mut Subscriber) -> Option<u64> {
	let mut group = track.recv_group().await.unwrap()?;
	whole(&mut group).await.unwrap();
	Some(group.start)
}

/// Another relay's grant of everything.
fn relayed() -> moq_auth::Grant {
	let all = Prefixes::all;
	let mut grant = linked(moq_auth::Grant::new(all(), all()));
	(grant.dial, grant.accept) = (all(), all());
	(grant.push, grant.listen) = (all(), all());
	grant
}

/// Three relays, each linked to the others.
async fn triangle(net: &mut Net) -> [Relay; 3] {
	let a = net.relay(vec![]).await;
	a.authority.grant("relay", relayed());
	let b = net.relay(vec![a.peer("relay")]).await;
	b.authority.grant("relay", relayed());
	let c = net.relay(vec![a.peer("relay"), b.peer("relay")]).await;
	settle().await;
	[a, b, c]
}

/// A crowd of clients on every relay pushes over a hundred tracks, each of which reaches the closest
/// collector once and whole. Nobody who reads broadcasts hears of any.
#[test]
fn a_crowd_reaches_its_collectors_unannounced() {
	run(|| async {
		const CLIENTS: usize = 12;
		const TRACKS: usize = 10;
		let mut net = Net::new();
		let relays = triangle(&mut net).await;
		for relay in &relays {
			relay.authority.grant("agent", pushes(&["logs"], &[]));
			relay.authority.grant("collector", pushes(&[], &["logs"]));
			relay
				.authority
				.grant("viewer", moq_auth::Grant::new(Prefixes::new(), Prefixes::all()));
		}
		let near = net.pusher(&relays[0], "collector").await;
		let far = net.pusher(&relays[1], "collector").await;
		let pool = [near.listen("logs"), far.listen("logs")];
		let viewer = net.viewer(&relays[1], "viewer").await;
		settle().await;

		let (mut agents, mut sent) = (Vec::new(), Vec::new());
		for index in 0..CLIENTS {
			let agent = net.pusher(&relays[index % 2], "agent").await;
			for number in 0..TRACKS {
				let track = source(&format!("{index}/{number}"), 0);
				append(&track, 0, 100);
				append(&track, 1, 100);
				let push = agent.push(&format!("logs/{index}"), &track);
				sent.push((push, track.finish().unwrap()));
			}
			agents.push(agent);
		}
		settle().await;
		let mut seen = std::collections::BTreeSet::new();
		for (at, listener) in pool.iter().enumerate() {
			for _ in 0..CLIENTS * TRACKS / 2 {
				let mut taken = listener.accept().await.accept(all());
				let name = taken.offer().track.clone();
				let client: usize = name.split_once('/').unwrap().0.parse().unwrap();
				assert_eq!(client % 2, at, "the closer collector takes it");
				assert_eq!([next(&mut taken).await, next(&mut taken).await], [Some(0), Some(1)]);
				assert_eq!(next(&mut taken).await, None);
				assert!(seen.insert(name), "taken twice");
			}
		}
		for (push, _) in &sent {
			push.closed().await.unwrap();
		}
		let mut routes = viewer.origin.consume().with_hidden(true).routes();
		assert!(routes.try_next().is_none(), "a push was announced");
		for relay in &relays {
			let mut routes = relay.cluster.origin.consume().with_hidden(true).routes();
			assert!(routes.try_next().is_none(), "a push reached the origin");
		}
	});
}

/// The rights to publish and subscribe, or to open tunnels, push nothing, and those to push and
/// listen neither publish, subscribe, nor open one.
#[test]
fn each_service_is_granted_alone() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		let mut other = moq_auth::Grant::new(Prefixes::all(), Prefixes::all());
		(other.dial, other.accept) = (Prefixes::all(), Prefixes::all());
		relay.authority.grant("other", other);
		relay.authority.grant("pushes", pushes(&["in"], &["out"]));
		relay.authority.grant("collector", pushes(&["out"], &["in"]));

		let collector = net.pusher(&relay, "collector").await;
		let taken = collector.listen("in");
		let other = net.pusher(&relay, "other").await;
		let _claimed = other.listen("out");
		let client = net.pusher(&relay, "pushes").await;
		settle().await;
		assert_eq!(other.refused("in").await, push::RefuseCode::UNAUTHORIZED);
		assert_eq!(collector.refused("out").await, push::RefuseCode::UNROUTABLE);
		assert_eq!(client.refused("out").await, push::RefuseCode::UNAUTHORIZED);
		let claimed = client.listen("out");
		settle().await;
		let _in = client.push("in/x", &source("t", 0));
		assert_eq!(taken.accept().await.offer().path, path("in/x"));
		let _out = collector.push("out/x", &source("t", 0));
		assert_eq!(claimed.accept().await.offer().path, path("out/x"));

		let end = net.client(&relay, "pushes").await;
		assert_eq!(end.refused("in").await, RefuseCode::UNAUTHORIZED);
		let granted = client.link.granted();
		assert!(
			granted.publish.is_empty() && granted.subscribe.is_empty(),
			"{granted:?}"
		);
		assert!(granted.dial.is_empty() && granted.accept.is_empty(), "{granted:?}");
	});
}

/// The auth server that admitted the publisher says who it is, and every relay past the first says the
/// same. Two that use one Identity stay two.
#[test]
fn metadata_reaches_the_listener_as_the_first_relay_said_it() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		b.authority.grant("relay", relayed());
		// Whoever listens is told of the publisher, never of itself.
		b.authority
			.grant("collector", named(pushes(&[], &["logs"]), "collector"));
		let collector = net.pusher(&b, "collector").await;
		let claimed = collector.listen("logs");
		for relay in [&a, &b] {
			relay.authority.grant("alice", named(pushes(&["logs"], &[]), "alice"));
			relay.authority.grant("bob", named(pushes(&["logs"], &[]), "bob"));
			relay.authority.grant("nobody", pushes(&["logs"], &[]));
			let mut held = Vec::new();
			for (token, said) in [
				("alice", who("alice")),
				("bob", who("bob")),
				("nobody", Metadata::default()),
			] {
				let client = net.pusher(relay, token).await;
				settle().await;
				let track = source("t", 0);
				append(&track, held.len() as u64, 10);
				let offer = Offer::new(path("logs/x"), "t").with_identity("same".parse().unwrap());
				let push = client.port.publish(offer, &track).unwrap();
				let taken = claimed.accept().await.accept(all());
				assert_eq!(taken.offer().identity, "same".parse().unwrap());
				assert_eq!(taken.offer().metadata, said, "{token}");
				held.push((client, push, track, taken));
			}
			for (at, (.., taken)) in held.iter_mut().enumerate() {
				assert_eq!(next(taken).await, Some(at as u64), "each keeps its own groups");
			}
		}
	});
}

/// Who publishes is the relay's to say: an end whose grant makes it no relay is refused for saying so,
/// each push alone, and one whose grant does is believed.
#[test]
fn a_client_may_not_say_who_publishes() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		relay.authority.grant("alice", named(pushes(&[""], &[]), "alice"));
		let word = linked(named(pushes(&[""], &[]), "a relay"));
		relay.authority.grant("relay", word);
		relay.authority.grant("collector", pushes(&[], &[""]));
		let collector = net.pusher(&relay, "collector").await;
		let claimed = collector.listen("logs");
		let pretender = net.pusher_as(&relay, "alice", Role::Mesh).await;
		let link = net.pusher_as(&relay, "relay", Role::Mesh).await;
		settle().await;

		let track = source("t", 0);
		let claiming = |end: &Pusher| {
			let mut offer = Offer::new(path("logs"), "t");
			offer.metadata = who("bob");
			end.port.publish(offer, &track).unwrap()
		};
		let refused = claiming(&pretender).closed().await;
		assert!(matches!(
			refused,
			Err(push::Error::Refused(push::RefuseCode::UNAUTHORIZED))
		));
		// Even one that says nobody.
		assert_eq!(pretender.refused("logs").await, push::RefuseCode::UNAUTHORIZED);
		assert!(pretender.link.poll_closed(&kio::Waiter::noop()).is_pending());
		// A link's word is taken, and its own metadata never put in its place.
		let _push = claiming(&link);
		assert_eq!(claimed.accept().await.offer().metadata, who("bob"));
	});
}

/// A relay admitted as a client speaks for nobody, whoever it says publishes through it.
#[test]
fn a_relay_taken_for_a_client_is_not_believed() {
	run(|| async {
		for trusted in [true, false] {
			let mut net = Net::new();
			let hub = net.relay(vec![]).await;
			let mut grant = relayed();
			grant.link = grant.link.filter(|_| trusted);
			hub.authority.grant("relay", grant);
			hub.authority.grant("collector", pushes(&[], &["logs"]));
			let site = net.relay(vec![hub.peer("relay")]).await;
			site.authority.grant("alice", named(pushes(&["logs"], &[]), "alice"));
			let collector = net.pusher(&hub, "collector").await;
			let claimed = collector.listen("logs");
			let alice = net.pusher(&site, "alice").await;
			settle().await;
			if trusted {
				let _push = alice.push("logs", &source("t", 0));
				assert_eq!(claimed.accept().await.offer().metadata, who("alice"));
				continue;
			}
			assert_eq!(alice.refused("logs").await, push::RefuseCode::UNAUTHORIZED);
			assert!(claimed.poll_accept(&kio::Waiter::noop()).is_pending());
		}
	});
}

/// Of a client's credentials, the one that lets it push says who pushes, not the one that lets it dial.
#[test]
fn a_push_is_named_by_the_credential_that_covers_it() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		relay.authority.grant("pushes", named(pushes(&["logs"], &[]), "pushes"));
		relay.authority.grant("dials", named(grant(&["logs"], &[]), "dials"));
		relay.authority.grant("collector", pushes(&[], &["logs"]));
		let collector = net.pusher(&relay, "collector").await;
		let claimed = collector.listen("logs");
		for (first, second) in [("pushes", "dials"), ("dials", "pushes")] {
			let client = net.pusher(&relay, first).await;
			let _presented = client.link.present(link::Credential::new(second).unwrap());
			settle().await;
			let _push = client.push("logs", &source("t", 0));
			assert_eq!(claimed.accept().await.offer().metadata, who("pushes"), "{first} first");
		}
	});
}

/// A re-check cuts the pushes it takes away on either side, and only those.
#[test]
fn a_recheck_cuts_only_the_pushes_it_takes_away() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = pair(&mut net, |peer| peer).await;
		b.authority.grant("relay", relayed());
		settle().await;
		a.authority.grant("agent", pushes(&[""], &[]));
		b.authority.grant("collector", pushes(&[], &[""]));
		let agent = net.pusher(&a, "agent").await;
		let collector = net.pusher(&b, "collector").await;
		let listeners = ["one", "two", "three"].map(|at| collector.listen(at));
		settle().await;
		let track = source("t", 0);
		let (mut pushed, mut taken) = (Vec::new(), Vec::new());
		for (at, listener) in ["one", "two", "three"].iter().zip(&listeners) {
			pushed.push(agent.push(at, &track));
			taken.push(listener.accept().await.accept(all()));
		}
		settle().await;
		a.authority.grant("agent", pushes(&["two", "three"], &[]));
		assert!(matches!(pushed[0].closed().await, Err(push::Error::Reset(_))));
		b.authority.grant("collector", pushes(&[], &["one", "three"]));
		assert!(matches!(pushed[1].closed().await, Err(push::Error::Reset(_))));
		for taken in &mut taken[..2] {
			assert!(taken.recv_group().await.is_err());
		}
		append(&track, 0, 10);
		assert_eq!(next(&mut taken[2]).await, Some(0));
		assert_eq!(agent.refused("one").await, push::RefuseCode::UNAUTHORIZED);
		assert_eq!(agent.refused("two").await, push::RefuseCode::UNROUTABLE);

		// A revoked lease ends the link, and what it pushed.
		a.authority.revoke("agent");
		assert!(matches!(pushed[2].closed().await, Err(push::Error::Reset(_))));
	});
}

/// A collector whose relay drains hears so, and the tracks pushed again go to another one while the
/// first still finishes what it holds.
#[test]
fn a_draining_collector_hands_over() {
	run(|| async {
		let mut net = Net::new();
		let relays = triangle(&mut net).await;
		for relay in &relays {
			relay.authority.grant("any", pushes(&[""], &[""]));
		}
		let [entry, leaving, staying] = &relays;
		let agent = net.pusher(entry, "any").await;
		let first = net.pusher(leaving, "any").await;
		let claimed = first.listen("logs");
		settle().await;
		let second = net.pusher(staying, "any").await;
		let track = source("t", 0);
		append(&track, 0, 10);
		let push = agent.push("logs", &track);
		let mut taken = claimed.accept().await.accept(all());
		assert_eq!(next(&mut taken).await, Some(0));
		let spare = second.listen("logs");
		settle().await;

		leaving.stop.start();
		let goaway = first.link.draining();
		kio::wait(|waiter| goaway.poll(waiter)).await.unwrap();
		settle().await;
		append(&track, 1, 10);
		assert_eq!(next(&mut taken).await, Some(1), "what it holds goes on");
		// It leaves as asked, and the agent pushes anew.
		first.link.close(CloseCode::NO_ERROR, "leaving");
		assert!(matches!(push.closed().await, Err(push::Error::Reset(_))));
		let _push = agent.push("logs", &track);
		let mut taken = spare.accept().await.accept(all());
		assert_eq!([next(&mut taken).await, next(&mut taken).await], [Some(0), Some(1)]);
	});
}

/// Each side of `[kixel]` bounds its own links.
#[test]
fn a_client_past_its_pushes_is_refused() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay_with(vec![], |options| options.kixel.client.pushes = 2).await;
		relay.authority.grant("any", pushes(&[""], &[""]));
		let agent = net.pusher(&relay, "any").await;
		// It listens for as many as each of two agents may push, one link each.
		let collector = net.pusher(&relay, "any").await;
		let claimed = collector.listen("logs");
		settle().await;
		let track = source("t", 0);
		let _held = [agent.push("logs", &track), agent.push("logs", &track)];
		let _taken = [
			claimed.accept().await.accept(all()),
			claimed.accept().await.accept(all()),
		];
		assert_eq!(agent.refused("logs").await, push::RefuseCode::NO_CAPACITY);
		let other = net.pusher(&relay, "any").await;
		assert_eq!(other.refused("logs").await, push::RefuseCode::NO_CAPACITY);
	});
}

/// The listener's own ranking decides what a full link carries, whatever the publishers say of
/// themselves, and a group that waited past its max delay is given up rather than sent late.
#[test]
fn a_full_link_carries_what_the_listener_ranks_first() {
	run(|| async {
		/// Bytes per second across the listener's link.
		const RATE: u64 = 1_250_000;
		/// What its queue holds before it drops, in time.
		const QUEUE: Duration = Duration::from_millis(400);
		const EVERY: Duration = Duration::from_millis(100);
		const DELAY: Duration = Duration::from_millis(800);
		const COUNT: u64 = 60;
		/// Each track is nearly all the link carries, so one of the two has to give.
		const BYTES: usize = RATE as usize * 8 / 100;

		for first in ["loud", "quiet"] {
			let mut net = Net::new();
			let relay = net.relay(vec![]).await;
			relay.authority.grant("any", pushes(&[""], &[""]));
			let collector = net.pusher(&relay, "any").await;
			let slow = IpAddr::V4(Ipv4Addr::new(10, 0, 0, net.hosts));
			let agent = net.pusher(&relay, "any").await;
			net.slow(&relay, slow, |path| {
				path.latency = Duration::from_millis(10);
				path.link.bottleneck = Some(Bottleneck::timed(RATE, QUEUE));
			});
			let claimed = collector.listen("logs");
			settle().await;

			let sources = [source("loud", i8::MAX), source("quiet", i8::MIN)];
			let pushed = sources.each_ref().map(|track| agent.push("logs", track));
			let mut takers = Vec::new();
			for _ in &sources {
				let incoming = claimed.accept().await;
				let priority = i8::from(incoming.offer().track == first);
				let tune = Tune::default().with_max_delay(DELAY).with_priority(priority);
				takers.push(incoming.accept(tune));
			}
			settle().await;
			let start = kio::clock::now();
			let writes = async {
				for at in 0..COUNT {
					for track in &sources {
						append(track, at * 100, BYTES);
					}
					kio::clock::sleep(EVERY).await;
				}
				// The link is quiet again long before anyone waits for the end.
				kio::clock::sleep(DELAY * 4).await;
				drop(pushed);
			};
			let reads = futures_util::future::join_all(takers.iter_mut().map(|taken| async {
				// Each group by itself, so one that is stuck holds up no other.
				let mut groups = Vec::new();
				while let Ok(Some(mut group)) = taken.recv_group().await {
					let due = start.saturating_add(Duration::from_millis(group.start));
					groups.push(sim::spawn(async move {
						(whole(&mut group).await).ok().map(|_| kio::clock::now() - due)
					}));
				}
				let took = futures_util::future::join_all(groups).await;
				let came: Vec<Duration> = took.into_iter().filter_map(|took| took.unwrap()).collect();
				let latest = came.iter().max().copied().unwrap_or_default();
				(taken.offer().track.clone(), came.len() as u64, latest)
			}));
			let ((), got) = tokio::join!(writes, reads);
			let count = |wanted: bool| got.iter().find(|(name, ..)| (name == first) == wanted).unwrap().1;
			assert!(count(true) >= COUNT * 3 / 4, "{first} went first: {got:?}");
			assert!(count(false) <= COUNT / 2, "{first} went first: {got:?}");
			// It is given up at the relay, so what already crosses the link's queue still comes.
			let bound = DELAY + EVERY + QUEUE * 2;
			assert!(
				got.iter().all(|(.., latest)| *latest <= bound),
				"too late to send: {got:?}"
			);
		}
	});
}

/// Groups cut short hold up neither the end of their track nor the whole groups beside them, and
/// the end takes no longer than word of it does.
#[test]
fn a_track_with_cut_groups_ends_at_once() {
	run(|| async {
		let mut net = Net::new();
		let [a, b, _] = triangle(&mut net).await;
		a.authority.grant("agent", pushes(&["logs"], &[]));
		b.authority.grant("collector", pushes(&[], &["logs"]));
		let collector = net.pusher(&b, "collector").await;
		let listener = collector.listen("logs");
		let agent = net.pusher(&a, "agent").await;
		settle().await;

		let track = source("t", 0);
		let push = agent.push("logs/x", &track);
		let mut taken = listener.accept().await.accept(all());
		settle().await;
		// Half are read before the reset, and the rest are reset as they go out.
		for ms in 0..20 {
			let at = Timestamp::from_millis(ms * 10).unwrap();
			let cut = track.append_group(frame::Frame::new(at, vec![0; 100])).unwrap();
			if ms % 2 == 0 {
				settle().await;
			}
			drop(cut);
			append(&track, ms * 10 + 5, 100);
		}
		settle().await;
		let from = kio::clock::now();
		let _done = track.finish().unwrap();
		let mut starts = Vec::new();
		while let Some(mut group) = taken.recv_group().await.unwrap() {
			if whole(&mut group).await.is_ok() {
				starts.push(group.start);
			}
		}
		push.closed().await.unwrap();
		let took = kio::clock::now().duration_since(from);
		assert_eq!(starts, (0..20).map(|ms| ms * 10 + 5).collect::<Vec<_>>());
		assert!(took < std::time::Duration::from_millis(250), "{took:?}");
	});
}
